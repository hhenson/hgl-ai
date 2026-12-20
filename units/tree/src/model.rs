//! Local forms of v2's records and validation. Only legacy records name a seat.
use crate::{Result, TreeError};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Default, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Seat(String);
impl TryFrom<String> for Seat {
    type Error = TreeError;
    fn try_from(s: String) -> Result<Self> {
        Self::new(s)
    }
}
impl Seat {
    pub fn new(s: impl Into<String>) -> Result<Self> {
        let s = s.into();
        if !valid_name(&s, true) {
            return Err(TreeError::Invalid("invalid seat".into()));
        }
        Ok(Self(s))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn absent(&self) -> bool {
        self.0.is_empty()
    }
}
pub fn valid_name(s: &str, seat: bool) -> bool {
    (1..=32).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || (seat && b == b'_')
        })
}
impl fmt::Display for Seat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskKey {
    pub repo: String,
    pub issue: u64,
}
impl fmt::Display for TaskKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.issue)
    }
}
pub fn tree_key(host: &str, seat: &Seat, task: &TaskKey, review: bool) -> String {
    if seat.absent() {
        format!("{host}={}={}", task.repo, task.issue)
    } else {
        format!(
            "{host}.{seat}.{}",
            crate::layout::task_dir_name(task, review)
        )
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewStamp {
    pub earlier: Option<String>,
    #[serde(flatten)]
    pub fields: serde_json::Map<String, serde_json::Value>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeRecord {
    /// HGL_NOTES generation of this admission, captured on delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_stream: Option<i128>,
    pub host: String,
    #[serde(default, skip_serializing_if = "Seat::absent")]
    pub seat: Seat,
    pub task: TaskKey,
    /// `true` for a reviewer's detached tree.
    #[serde(default)]
    pub review: bool,
    pub path: String,
    pub branch: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub size_bytes: u64,
    /// Model families whose turns ran in an implementor tree: the task's authors (ROLE-11).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub families: Vec<String>,
    /// The task's class, as its notes last set it (docs/roles.md §3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The stream sequence of the note that last set `class` (PROTO-21).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_seq: Option<u64>,
    /// Generation of class_seq, independent of a later unclassed handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_stream: Option<i128>,
    /// Generation of seq at creation, independent of later handoffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_stream: Option<i128>,
    /// The stream sequence of the note whose turn made the tree (PROTO-14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// The stream sequence of the newest `assign` or `sendback` a turn in this tree ran:
    /// of a task's implementor trees, the one with the newest (or else `seq`) is its current
    /// seat, which verdicts go to (PROTO-21). A reused tree takes the later handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_seq: Option<u64>,
    /// The stream sequence of the newest `assign` admitted to this tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_seq: Option<u64>,
    /// Origin of `assign_done_seq`. A later Sendback can advance
    /// `notes_stream` without completing another assignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_done_stream: Option<i128>,
    /// The stream sequence of the newest `assign` whose turn completed cleanly in this tree
    /// (hgl-ai#467): a redelivery of that assignment after a lost ack starts no second turn.
    /// On a cumulative review tree, the completed Review sequence awaiting HGL_ENDED.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_done_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_start: Option<Box<serde_json::Value>>,
}

impl TreeRecord {
    pub fn key(&self) -> String {
        tree_key(&self.host, &self.seat, &self.task, self.review)
    }
}
/// UTC timestamp in the protocol's compact form, `YYYYMMDDTHHMMSSZ`.
pub fn utc_stamp(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

pub fn utc_now_stamp() -> String {
    utc_stamp(chrono::Utc::now())
}

/// A compact stamp read back: exactly `YYYYMMDDTHHMMSSZ`, ASCII digits, a real time.
pub fn parse_stamp(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let b = s.as_bytes();
    let shape = b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit);
    if !shape {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|n| n.and_utc())
}

pub fn check_branch(branch: &str) -> Result<()> {
    if branch.is_empty()
        || branch.len() > 255
        || branch.starts_with('-')
        || branch == "HEAD"
        || branch == "@"
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("@{")
        || branch
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
        || branch
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(TreeError::Invalid("invalid PR head branch".into()));
    }
    Ok(())
}

pub fn check_head(h: &str) -> Result<()> {
    if h.len() == 40
        && h.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err(TreeError::Invalid("invalid commit".into()))
    }
}
pub fn check_task_repo(repo: &str) -> Result<()> {
    if repo.is_empty()
        || repo.len() > 100
        || repo.starts_with('.')
        || repo.ends_with('.')
        || repo.contains("..")
        || !repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(TreeError::Invalid(
            "invalid repository name: use a bare repository name such as hgl-ai".into(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Remote {
    pub clone_url: String,
    #[serde(default)]
    pub branch_prefix: String,
}
impl Remote {
    pub fn clone_url_for(&self, repo: &str) -> String {
        self.clone_url.replace("{repo}", repo)
    }
}
