//! The task directory record and worktree requests and results shared by bridge and roles.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Seat, TaskKey};

/// `task.json`: what the bridge knows about one task directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFile {
    pub seat: Seat,
    pub repo: String,
    pub issue: u64,
    #[serde(default)]
    pub review: bool,
    /// The reviewed head (review trees).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The implementor's branch; `None` for a detached review tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The ref the tree started from (`origin/main` unless the note named a base).
    pub base: String,
    /// The commit `base` named at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// `HEAD` right after creation; commits from here on are the task's own.
    pub start: String,
    pub created_at: String,
    /// Review trees: files that did not merge; empty when `head` merged onto `main`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// Review trees: the request's round, earlier head and findings (hgl-ai#1798). A tree
    /// made for a request without one has none and is not told a round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<crate::ReviewStamp>,
    /// Review trees: the stamp's earlier head is in the checkout, so
    /// `git diff <earlier> <head>` works with no fetch. False when the commit is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier_fetched: bool,
    /// Review trees: the other members of the review set this tree's turn reviews
    /// (hgl-ai#1769), each in its own review tree beside this one, in this repository.
    /// A receipt may name any; it is stamped with that member's pull request and head.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub set: Vec<crate::SetMember>,
    /// Agent session ids by runtime, from the task's previous turns.
    #[serde(default)]
    pub sessions: BTreeMap<String, String>,
    /// The stream sequence of the note whose turn made the tree (PROTO-14): an ending
    /// note with a lower one is older than the tree and leaves it alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Model families whose turns ran in this tree (implementor trees): the task's authors,
    /// which a review's family must differ from (ROLE-11).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub families: Vec<crate::Family>,
    /// The task's class (docs/roles.md §3): from its `assign`, moved up by a `sendback`
    /// that carries a higher one (ROLE-15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<crate::TaskClass>,
    /// The stream sequence of the note that last set `class`: a class note with a lower one
    /// (an older note delivered again) changes nothing (PROTO-21).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_seq: Option<u64>,
    /// The stream sequence of the newest `assign` or `sendback` a turn in this tree ran
    /// (PROTO-21): verdicts go to the task's tree with the newest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_seq: Option<u64>,
    /// The stream sequence of the newest `assign` whose turn completed cleanly in this tree
    /// (hgl-ai#467): a redelivery of that assignment after a lost ack starts no second turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_done_seq: Option<u64>,
    /// The last sequence start admitted here, including its broker message ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_start: Option<Box<crate::SequenceAdmission>>,
    /// Implementor trees: the local branch when it differs from the remote branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_branch: Option<String>,
    /// Implementor trees: known PR number cached for bounded turn-end Ready recovery
    /// (hgl-ai#1945).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_pr: Option<u64>,
    /// Highest forge comment id on `ready_pr` already observed or delivered by Ready
    /// recovery (hgl-ai#1945).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_comment_id: Option<u64>,
    /// Pre-turn watermark for an in-flight or hold-deferred Ready recovery (hgl-ai#1945).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_baseline: Option<ReadyBaseline>,
    /// Pending Ready recovery note persisted before hub send (hgl-ai#1945).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_ready: Option<PendingReady>,
}

/// Pre-turn watermark for turn-end Ready recovery (hgl-ai#1945): persisted before
/// spawning the turn so redelivery after a bridge restart or forge hold keeps the
/// original forge comment baseline instead of resetting to the new attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadyBaseline {
    /// Minimum stream sequence of the turn's trigger notes.
    pub seq: u64,
    /// Known PR number when the turn started, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Highest forge comment id on `pr` observed before the turn started.
    #[serde(default)]
    pub comment_id: u64,
    /// Tree `HEAD` before the turn started, if readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Set once the agent turn finished cleanly and only the forge Ready-recovery check
    /// was deferred by an active forge hold (so retrying after the hold does not re-run
    /// the agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_head: Option<String>,
    /// When `deferred_head` is set, any silent-ending failure reason to report if no
    /// Ready comment is found once the hold clears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred_silent: Option<String>,
}

/// Pending turn-end Ready handoff persisted before hub publication (hgl-ai#1945):
/// survives a restart or lost acknowledgement and publishes at most once under `msg_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingReady {
    pub pr: u64,
    pub head: String,
    pub comment_id: u64,
    pub msg_id: String,
    pub recipient: Seat,
    pub body: String,
    #[serde(default)]
    pub floor: u64,
}

impl TaskFile {
    /// The local branch checked out in an implementor tree.
    pub fn local(&self) -> Option<&str> {
        self.local_branch.as_deref().or(self.branch.as_deref())
    }
}

impl TaskFile {
    /// The set member a receipt body names, if it names one.
    pub fn set_member(&self, receipt_body: &str) -> Option<&crate::SetMember> {
        let (repo, pr) = crate::review_stamp::receipt_names(receipt_body)?;
        self.set
            .iter()
            .find(|m| m.pr == pr && repo.eq_ignore_ascii_case(&self.repo))
    }

    pub fn task(&self) -> TaskKey {
        TaskKey {
            repo: self.repo.clone(),
            issue: self.issue,
        }
    }
}

/// What to create.
#[derive(Debug, Clone)]
pub enum Create {
    /// An implementor tree at the task head fetched from origin, else at `base` (default
    /// `main`): nothing local chooses the commit (TREE-START, hgl-ai#89). A pushed or local
    /// `<prefix>q<issue>-*` branch names it whatever its slug; a new one is
    /// `<prefix>q<issue>-<slug>` of the issue's title (`Trees::create_for`), else of
    /// `title`, the note's first line (`slug::note_slug`).
    Implement { title: String, base: Option<String> },
    /// An implementor tree bound to the PR branch on origin. Each verdict must name
    /// the pushed head or one of its ancestors.
    PullRequest {
        branch: String,
        verdict_heads: Vec<String>,
        base: Option<String>,
    },
    /// A reviewer tree: `head` merged onto `base` (default `main`), detached.
    Review {
        head: String,
        base: Option<String>,
        /// The request's stamp: its earlier head is fetched into the tree's clone.
        stamp: Option<crate::ReviewStamp>,
    },
}

/// What `Trees::remove` did, for the cleanup receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub key: String,
    pub dir: PathBuf,
    /// The task's branch (its name on the remote).
    pub branch: Option<String>,
    /// The local branch deleted with it: the task's branch, or the tree's own
    /// `<branch>@<seat>` when it had one.
    pub local_branch: Option<String>,
    pub freed_bytes: u64,
    /// Patch of uncommitted changes and unpushed commits, when there were any.
    pub salvage: Option<PathBuf>,
}
