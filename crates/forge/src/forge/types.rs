//! Shared port data types and error classifiers owned by the forge group
//! (`docs/design.md` §13, hgl-ai#949). Flow modules re-export these so callers keep the
//! same paths.

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;

use super::{CommentProgress, IssueCommentBatch};
use crate::{Error, Result, invalid};

/// `CHECKS` of a table row: the head commit's status check rollup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checks {
    Pass,
    Fail,
    Pending,
    None,
}

impl Checks {
    pub fn as_str(self) -> &'static str {
        match self {
            Checks::Pass => "pass",
            Checks::Fail => "fail",
            Checks::Pending => "pending",
            Checks::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Checks> {
        Some(match s {
            "pass" => Checks::Pass,
            "fail" => Checks::Fail,
            "pending" => Checks::Pending,
            "none" => Checks::None,
            _ => return None,
        })
    }

    /// From GraphQL's `StatusCheckRollup.state`; no rollup is `none`.
    pub fn from_rollup(state: Option<&str>) -> Checks {
        match state {
            None => Checks::None,
            Some("SUCCESS") => Checks::Pass,
            Some("FAILURE") | Some("ERROR") => Checks::Fail,
            Some(_) => Checks::Pending,
        }
    }
}

/// GraphQL's own `rateLimit` (the REST figure for GraphQL is not reliable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimit {
    pub limit: u64,
    pub cost: u64,
    pub remaining: u64,
    pub reset_at: String,
}

impl RateLimit {
    /// The allowance a provider without one reports: never low, so no `hold` follows it.
    pub fn unmetered() -> Self {
        Self {
            limit: 0,
            cost: 0,
            remaining: u64::MAX,
            reset_at: String::new(),
        }
    }

    pub fn before_next_page(&self, floor: u64) -> Result<()> {
        if self.low(floor) {
            return Err(Error::GraphqlReserve(self.clone()));
        }
        Ok(())
    }

    pub fn low(&self, floor: u64) -> bool {
        self.remaining <= floor.max(self.limit / 5)
    }
}

/// A time as the protocol writes it: RFC 3339 (`2026-11-27T08:55:49Z`) or the compact
/// `20261127T085549Z`; minutes-only forms (`2026-11-27T08:55Z`) are read too.
pub fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.with_timezone(&Utc));
    }
    for f in ["%Y%m%dT%H%M%SZ", "%Y-%m-%dT%H:%MZ", "%Y-%m-%dT%H:%M:%SZ"] {
        if let Ok(t) = NaiveDateTime::parse_from_str(s, f) {
            return Some(Utc.from_utc_datetime(&t));
        }
    }
    None
}

/// Whether a `hold` value still holds at `now`. A value that names no time holds.
pub fn hold_active(value: &str, now: DateTime<Utc>) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return false;
    }
    match parse_time(v.split_whitespace().next().unwrap_or(v)) {
        Some(t) => now < t,
        None => true,
    }
}

/// One comment, from REST or GraphQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
}

/// One pull request review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    pub author: String,
    pub commit: Option<String>,
    pub state: String,
    pub url: Option<String>,
}

fn str_at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut v = v;
    for p in path {
        v = v.get(p)?;
    }
    v.as_str()
}

/// Match account logins, ignoring letter case and the bot suffix.
pub fn same_account(login: &str, expected: &str) -> bool {
    let login = login.strip_suffix("[bot]").unwrap_or(login);
    let expected = expected.strip_suffix("[bot]").unwrap_or(expected);
    !login.is_empty() && login.eq_ignore_ascii_case(expected)
}

pub(super) fn issue_comment_batch(
    body: &str,
    progress: impl FnOnce(&[u64]) -> CommentProgress,
) -> crate::Result<IssueCommentBatch> {
    let rows: Vec<Value> =
        serde_json::from_str(body).map_err(|_| crate::invalid("invalid issue comment page"))?;
    let ids: Option<Vec<_>> = rows
        .iter()
        .map(|row| {
            row["body"].as_str()?;
            row["user"]["login"]
                .as_str()
                .filter(|login| !login.is_empty())?;
            row["id"].as_u64().filter(|id| *id != 0)
        })
        .collect();
    Ok(IssueCommentBatch {
        progress: ids.as_deref().map_or(CommentProgress::Incomplete, progress),
        comments: rows.iter().map(Comment::from_rest).collect(),
    })
}

impl Comment {
    /// From a REST issue comment (`user.login`, `created_at`).
    pub fn from_rest(v: &Value) -> Comment {
        Comment {
            author: str_at(v, &["user", "login"]).unwrap_or("").to_string(),
            body: str_at(v, &["body"]).unwrap_or("").to_string(),
            created_at: str_at(v, &["created_at"]).unwrap_or("").to_string(),
            updated_at: str_at(v, &["updated_at"]).unwrap_or("").to_string(),
        }
    }

    /// From a GraphQL `IssueComment` (`author.login`, `createdAt`).
    pub fn from_graphql(v: &Value) -> Comment {
        Comment {
            author: str_at(v, &["author", "login"]).unwrap_or("").to_string(),
            body: str_at(v, &["body"]).unwrap_or("").to_string(),
            created_at: str_at(v, &["createdAt"]).unwrap_or("").to_string(),
            updated_at: str_at(v, &["updatedAt"]).unwrap_or("").to_string(),
        }
    }
}

impl Review {
    pub fn from_rest(v: &Value) -> Review {
        Review {
            author: str_at(v, &["user", "login"]).unwrap_or("").to_string(),
            commit: str_at(v, &["commit_id"]).map(String::from),
            state: str_at(v, &["state"]).unwrap_or("").to_string(),
            url: str_at(v, &["html_url"]).map(String::from),
        }
    }

    pub fn from_graphql(v: &Value) -> Review {
        Review {
            author: str_at(v, &["author", "login"]).unwrap_or("").to_string(),
            commit: str_at(v, &["commit", "oid"]).map(String::from),
            state: str_at(v, &["state"]).unwrap_or("").to_string(),
            url: str_at(v, &["url"]).map(String::from),
        }
    }
}

/// What a merge request came to (the intent's rows 2 to 7, hgl-ai#123). Only an answer
/// GitHub gave and was read says the request is not in: a 4xx to the request, or `failed`
/// for its id. Everything else (no exit, EOF, a timeout, 5xx, an answer that cannot be
/// read) may have left with the request in, so the intent is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// GitHub reported the merge done.
    Merged { uuid: Option<String> },
    /// GitHub answered the request itself with HTTP 4xx (another request pending that is
    /// not this one included): this request is not in. It says nothing about an earlier
    /// request of the same intent (row 2a). `stop`: refused credentials or a rate limit,
    /// the caller's once the intent is settled.
    Refused { why: String, stop: Option<Stop> },
    /// Accepted as `uuid`, then reported `failed` for that id: nothing of this request is
    /// pending (row 6).
    Failed {
        uuid: String,
        why: String,
        /// Said by a poll of `uuid` (row 6), not by the merge request's own answer.
        polled: bool,
    },
    /// No answer of GitHub's read: the request may be in (row 3).
    NoAnswer { why: String, stop: Option<Stop> },
    /// Accepted, and not reported done by the deadline, queued, or its result unreadable:
    /// GitHub may still merge it (rows 4, 7). `stop`: the poll was refused credentials or
    /// rate limited, the caller's once the intent is kept.
    Pending {
        uuid: Option<String>,
        why: String,
        stop: Option<Stop>,
    },
    /// Accepted as `uuid`; the hold began before it was polled (row 13): not asked about.
    Held { uuid: String, until: String },
}

/// A failure the caller handles itself: waiting in this attempt does not cure it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    Auth(String),
    RateLimited(String),
    Unsupported(String),
}

impl Stop {
    /// The stop an error is, its text bounded (GitHub's text, shown in an error line).
    pub fn of(e: &Error) -> Option<Stop> {
        match e {
            Error::Auth(_) => Some(Stop::Auth("landing credentials refused".into())),
            Error::RateLimited(_) => Some(Stop::RateLimited("landing request".into())),
            Error::Unsupported(op) => Some(Stop::Unsupported(op.clone())),
            _ => None,
        }
    }

    pub fn into_error(self) -> Error {
        match self {
            Stop::Auth(m) => Error::Auth(m),
            Stop::RateLimited(m) => Error::RateLimited(m),
            Stop::Unsupported(op) => Error::Unsupported(op),
        }
    }
}

impl Merge {
    /// The request's id, when GitHub gave one.
    pub fn uuid(&self) -> Option<&str> {
        match self {
            Merge::Merged { uuid } | Merge::Pending { uuid, .. } => uuid.as_deref(),
            Merge::Failed { uuid, .. } | Merge::Held { uuid, .. } => Some(uuid),
            Merge::Refused { .. } | Merge::NoAnswer { .. } => None,
        }
    }

    /// Whether the request may be in, or is: it got no answer or was accepted (the intent
    /// is `sent` from now on, row 3, 4).
    pub fn may_be_in(&self) -> bool {
        matches!(
            self,
            Merge::Merged { .. }
                | Merge::NoAnswer { .. }
                | Merge::Pending { .. }
                | Merge::Held { .. }
        )
    }
}

/// What the merge request itself came to: an end, or accepted as `uuid`, to
/// be recorded before it is polled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    Done(Merge),
    Accepted { uuid: String, last: String },
}

/// The merge request's answer and any failure it reported before polling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    pub asked: Asked,
    pub failure: Option<String>,
}

impl Submission {
    pub fn new(asked: Asked) -> Self {
        Self {
            asked,
            failure: None,
        }
    }
}

pub const FAILED: &str = "asynchronous merge failed";

/// Files of a comparison for gate overlap checks; `whole == false` when the provider
/// reported the comparison incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileList {
    pub files: Vec<String>,
    pub whole: bool,
}

pub fn landing_read_error(error: Error) -> Error {
    // GitHub diagnostics can include arbitrary response text or paths. The gate only
    // needs to distinguish a rate limit or the landing guard from a failed tier read.
    match error {
        Error::RateLimited(_) => Error::RateLimited("reading the landing tier".into()),
        Error::Held { .. }
        | Error::LeaseLost(_)
        | Error::Bus(_)
        | Error::TierComparisonLimit
        | Error::Unsupported(_) => error,
        _ => invalid("could not verify the landing tier at the current head and main"),
    }
}

/// Read the landing hold from either provider's pull request response.
pub(super) fn pull_held(pr: &Value) -> Result<bool> {
    let Some(labels) = pr.get("labels") else {
        return Ok(false);
    };
    let unreadable = || invalid("unreadable landing labels");
    let mut held = false;
    for label in labels.as_array().ok_or_else(unreadable)? {
        held |= super::is_landing_hold(label["name"].as_str().ok_or_else(unreadable)?);
    }
    Ok(held)
}

pub fn label_tier(pr: &Value) -> Option<u8> {
    pr.get("labels")?
        .as_array()?
        .iter()
        .filter_map(|label| {
            let name = label.get("name")?.as_str()?;
            (1..=3).find(|tier| name.eq_ignore_ascii_case(&format!("tier-{tier}")))
        })
        .max()
}

/// [`super::LandPull`] from a `pulls/N` object. Every field it decides on must be present and of its
/// type: a missing label list is an error, never "no labels".
pub fn parse_land_pull(v: &Value) -> Result<super::LandPull> {
    let bad = |what: &str| Error::Response {
        what: "pull request".into(),
        msg: format!("no {what}"),
    };
    let text = |v: &Value, what: &str| {
        v.as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| bad(what))
    };
    let head = text(&v["head"]["sha"], "head.sha")?;
    hgl_ai_proto::check_head(&head).map_err(|_| bad("40-hex head.sha"))?;
    let labels = v["labels"]
        .as_array()
        .ok_or_else(|| bad("labels list"))?
        .iter()
        .map(|l| text(&l["name"], "label name"))
        .collect::<Result<Vec<_>>>()?;
    Ok(super::LandPull {
        number: v["number"].as_u64().ok_or_else(|| bad("number"))?,
        state: text(&v["state"], "state")?,
        merged: v["merged"].as_bool().ok_or_else(|| bad("merged boolean"))?,
        draft: v["draft"].as_bool().ok_or_else(|| bad("draft boolean"))?,
        base: text(&v["base"]["ref"], "base.ref")?,
        head: head.to_ascii_lowercase(),
        branch: text(&v["head"]["ref"], "head.ref")?,
        head_repo: v["head"]["repo"]["full_name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        author: v["user"]["login"].as_str().map(str::to_owned),
        labels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollup_states() {
        assert_eq!(Checks::from_rollup(None), Checks::None);
        assert_eq!(Checks::from_rollup(Some("SUCCESS")), Checks::Pass);
        assert_eq!(Checks::from_rollup(Some("ERROR")), Checks::Fail);
        assert_eq!(Checks::from_rollup(Some("EXPECTED")), Checks::Pending);
    }

    #[test]
    fn parse_time_and_hold_active_forms() {
        let now = parse_time("2026-01-05T12:00:00Z").unwrap();
        assert!(hold_active("2026-01-05T12:55:49Z", now));
        assert!(hold_active("20260105T125549Z", now));
        assert!(!hold_active("2026-01-05T11:59Z", now));
        assert!(hold_active("until the owner says", now));
        assert!(!hold_active("", now));
    }
}
