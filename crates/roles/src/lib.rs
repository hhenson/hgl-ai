//! Worktree preparation and checks, role prompts, and turn completion.

pub(crate) mod cleanup;
mod finish;
mod note_checks;
mod note_send;
pub mod precheck;
pub mod prompt;
pub mod reclaim;
pub(crate) mod record;
mod report;
mod salvage;
pub mod screen;
mod service;
mod soft_limit;
pub(crate) mod turn;

pub use note_send::{AssignmentPublisher, LandCheck, ReviewImporter};
pub use service::{Deps, Service};

/// A standing fleet `Ready` comment posted on the task's open pull request at its pushed
/// head during the current turn (hgl-ai#1945).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedReady {
    pub pr: u64,
    pub head: String,
    pub comment_id: u64,
}

/// Answers an issue's GitHub title, which names a new implementor branch (WORK §2 step 3);
/// else why not (a failed or timed-out `gh`, its stderr), and the note's line names it.
pub trait IssueTitle {
    fn issue_title(&self, repo: &str, issue: u64) -> std::result::Result<String, String>;
    fn branch_merged(&self, _repo: &str, _branch: &str) -> std::result::Result<bool, String> {
        Ok(false)
    }
    /// Head of a same-repository open PR for this task and branch.
    fn task_branch_head(
        &self,
        _repo: &str,
        _issue: u64,
        _branch: &str,
    ) -> std::result::Result<Option<String>, String> {
        Ok(None)
    }
    /// Head branch and commit if this task number itself names an open PR.
    fn task_pr(
        &self,
        _repo: &str,
        _issue: u64,
    ) -> std::result::Result<Option<(String, String)>, String> {
        Ok(None)
    }
    /// Exact head of an open same-repository PR, if one exists for this branch.
    fn open_branch_head(
        &self,
        _repo: &str,
        _branch: &str,
    ) -> std::result::Result<Option<String>, String> {
        Ok(None)
    }
    /// Highest forge comment id on `repo#pr` (0 when none), for pre-turn Ready
    /// attribution without relying on wall clocks (hgl-ai#1945).
    fn pr_comment_watermark(&self, _repo: &str, _pr: u64) -> std::result::Result<u64, String> {
        Ok(0)
    }
    /// A standing fleet `Ready` comment on the open same-repository PR for `branch` at
    /// `head`, strictly after `after_comment_id`, signed by `seat` and naming that PR
    /// (hgl-ai#1945). Uses `known_pr` directly when available; only scans open branch PRs
    /// when `known_pr` is `None` and `allow_branch_scan` is `true`.
    #[allow(clippy::too_many_arguments)]
    fn posted_ready(
        &self,
        _repo: &str,
        _branch: &str,
        _head: &str,
        _seat: &str,
        _known_pr: Option<u64>,
        _after_comment_id: u64,
        _allow_branch_scan: bool,
    ) -> std::result::Result<Option<PostedReady>, String> {
        Ok(None)
    }
    /// Fence immediately before Ready recovery publication: confirm `repo#pr` is still
    /// open on `branch` at exact `head` and `comment_id` is still the standing fleet
    /// `Ready` comment for `seat` naming `repo#pr` (hgl-ai#1945).
    fn confirm_ready(
        &self,
        _repo: &str,
        _pr: u64,
        _branch: &str,
        _head: &str,
        _seat: &str,
        _comment_id: u64,
    ) -> std::result::Result<bool, String> {
        Ok(true)
    }
}

impl<F: Fn(&str, u64) -> std::result::Result<String, String>> IssueTitle for F {
    fn issue_title(&self, repo: &str, issue: u64) -> std::result::Result<String, String> {
        self(repo, issue)
    }
}

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;
