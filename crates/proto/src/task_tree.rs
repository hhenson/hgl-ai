//! The task directory record and worktree requests and results shared by bridge and roles.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Seat, TaskKey};

/// `task.json`: what the bridge knows about one task directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFile {
    /// HGL_NOTES generation of this admission, captured on delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes_stream: Option<i128>,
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
    /// Generation of class_seq, independent of a later unclassed handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_stream: Option<i128>,
    /// Generation of seq at creation, independent of later handoffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_stream: Option<i128>,
    /// The stream sequence of the newest `assign` or `sendback` a turn in this tree ran
    /// (PROTO-21): verdicts go to the task's tree with the newest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_seq: Option<u64>,
    /// The stream sequence of the newest `assign` admitted to this tree (even if a later
    /// `sendback` in the same or a subsequent turn advances `handoff_seq`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_seq: Option<u64>,
    /// Stream of the completed assignment, independent of later handoffs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assign_done_stream: Option<i128>,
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
}

impl TaskFile {
    /// A legacy class sequence shares the checkout's handoff generation.
    pub fn class_position(&self) -> Option<(Option<i128>, u64)> {
        self.class_seq
            .map(|n| (self.class_stream.or(self.notes_stream), n))
    }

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

    /// An interrupted assignment can replay while a follow-up is using the
    /// checkout. A legacy checkout has no stream to rule out that replay.
    pub fn unfinished_assign(&self, stream: Option<i128>) -> Option<u64> {
        if self.review || (self.notes_stream.is_some() && self.notes_stream != stream) {
            return None;
        }
        self.assign_seq
            .or_else(|| self.handoff_seq.is_none().then_some(self.seq).flatten())
            .filter(|seq| {
                self.assign_done_stream != self.notes_stream || self.assign_done_seq < Some(*seq)
            })
    }

    /// Highest stream sequence of an assignment or handoff recorded on this tree.
    pub fn effective_seq(&self) -> Option<u64> {
        if self.notes_stream.is_some() {
            // Creation and completion may belong to a retired stream.
            return self.handoff_seq.or(self.assign_seq).or(self.seq);
        }
        [
            self.seq,
            self.assign_seq,
            self.handoff_seq,
            self.assign_done_seq,
        ]
        .into_iter()
        .flatten()
        .max()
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
