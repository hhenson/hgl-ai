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
mod silence;
mod soft_limit;
pub(crate) mod turn;

pub use note_send::{AssignmentPublisher, LandCheck, NotePublishers, ReviewImporter};
#[cfg(feature = "test-util")]
pub use note_send::{publish_land_fixture, publish_review_fixture};
pub use service::{Deps, Service};

/// A standing fleet `Ready` comment on the task's open pull request at its pushed head
/// (hgl-ai#1945).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedReady {
    pub pr: u64,
    pub head: String,
}

/// Answers an issue's GitHub title, which names a new implementor branch (WORK §2 step 3);
/// else why not (a failed or timed-out `gh`, its stderr), and the note's line names it.
pub trait IssueTitle {
    fn issue_title(&self, repo: &str, issue: u64) -> std::result::Result<String, String>;
}

/// Branch and pull request evidence for creating or adopting a checkout.
pub trait TaskPulls: Send + Sync {
    fn branch_merged(
        &self,
        _trees: &hgl_ai_tree::Trees,
        _repo: &str,
        _base: &str,
        _branch: &str,
    ) -> std::result::Result<bool, String> {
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
}

impl TaskPulls for hgl_ai_tree::stale::Unknown {}

pub trait ReadyLookup: Send + Sync {
    /// A standing fleet `Ready` comment on the unique open same-repository PR for `branch`
    /// at `head`, signed by `seat` and naming that PR (hgl-ai#1945).
    fn posted_ready(
        &self,
        _repo: &str,
        _branch: &str,
        _head: &str,
        _seat: &str,
    ) -> std::result::Result<Option<PostedReady>, String>;
}

impl ReadyLookup for hgl_ai_tree::stale::Unknown {
    fn posted_ready(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Option<PostedReady>, String> {
        Ok(None)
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
