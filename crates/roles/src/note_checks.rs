//! Worktree checks for stamping a role's outgoing notes.

use hgl_ai_proto::redact::single_line;
use hgl_ai_tree::TaskFile;

use crate::note_send::TurnContext;
use hgl_ai_bridge::note_send::refusal;

/// Result of checking whether a task tree is clean at its branch's pushed head (hgl-ai#1945).
/// Distinct from operational `git`/`ls-remote` failures, which return `Err` and are never
/// silently treated as `NotPushed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PushState {
    Pushed(String),
    NotPushed,
}

impl TurnContext {
    /// The tree's `HEAD`: the implementor's head for every note of the turn.
    pub(crate) async fn tree_head(&self) -> Result<String, String> {
        let out = self
            .git_run(vec!["rev-parse".into(), "HEAD".into()])
            .await?;
        let head = out.trim().to_string();
        if !hgl_ai_proto::turns::is_head(&head) {
            return Err(refusal(format!(
                "the task tree's HEAD is not a full commit id: {}",
                single_line(&head, 80)
            )));
        }
        Ok(head)
    }

    /// Classify the task tree for turn-end Ready recovery: `Ok(Pushed(head))` when clean
    /// and matching `origin/<branch>`, `Ok(NotPushed)` when dirty, branchless, unpushed or
    /// diverged, and `Err` on operational `git`/`ls-remote` failures so they are never
    /// dropped silently (hgl-ai#1945).
    pub(crate) async fn check_push_state(&self, task: &TaskFile) -> Result<PushState, String> {
        let status = self
            .git_run(vec!["status".into(), "--porcelain".into()])
            .await
            .map_err(|e| format!("cannot read the task tree: {e}"))?;
        if status.lines().any(|line| !line.is_empty()) {
            return Ok(PushState::NotPushed);
        }
        let Some(branch) = task.branch.as_deref().filter(|branch| !branch.is_empty()) else {
            return Ok(PushState::NotPushed);
        };
        let head = self.tree_head().await?;
        let refname = format!("refs/heads/{branch}");
        let listed = self
            .git_run(vec!["ls-remote".into(), "origin".into(), refname.clone()])
            .await
            .map_err(|e| format!("cannot read the pushed head of {branch}: {e}"))?;
        let pushed = listed.lines().find_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            (name == refname && hgl_ai_proto::turns::is_head(sha)).then(|| sha.to_string())
        });
        match pushed {
            Some(pushed) if pushed == head => Ok(PushState::Pushed(head)),
            _ => Ok(PushState::NotPushed),
        }
    }

    /// A Ready is only sent from a clean tree at the branch's pushed head (hgl-ai#475):
    /// the bridge names both commits when they differ.
    ///
    /// The head is checked against the branch the tree is on: a task with several open
    /// PRs switches branches in its one tree, and the registered branch stays the first
    /// one until a turn boundary adopts another (hgl-ai#2598). A detached checkout keeps
    /// the registered branch.
    pub(crate) async fn check_ready(&self, task: &TaskFile, head: &str) -> Result<(), String> {
        let branch = self.ready_branch(task).await;
        require_pushed(branch.as_deref(), head, |args| self.git_run(args)).await
    }

    /// The remote branch a Ready's head is checked against: the checked-out branch when it
    /// is a valid branch other than the task's own local one, else the registered branch.
    async fn ready_branch(&self, task: &TaskFile) -> Option<String> {
        let checked_out = self
            .git_run(vec![
                "symbolic-ref".into(),
                "--quiet".into(),
                "--short".into(),
                "HEAD".into(),
            ])
            .await
            .ok()
            .map(|out| out.trim().to_string())
            .filter(|name| !name.is_empty() && hgl_ai_proto::check_branch(name).is_ok());
        match checked_out {
            Some(name) if task.local() != Some(name.as_str()) => Some(name),
            _ => task.branch.clone(),
        }
    }

    async fn git_run(&self, args: Vec<String>) -> Result<String, String> {
        let git = self.git.clone();
        let cwd = self.checkout.clone();
        let joined = args.join(" ");
        let out = tokio::task::spawn_blocking(move || git.run(&cwd, args))
            .await
            .map_err(|e| refusal(format!("git {joined}: {e}")))?
            .map_err(|e| refusal(format!("git {joined}: {e}")))?;
        Ok(out)
    }
}

async fn require_pushed<F: Future<Output = Result<String, String>> + Send>(
    branch: Option<&str>,
    head: &str,
    git: impl Fn(Vec<String>) -> F,
) -> Result<(), String> {
    let status = git(vec!["status".into(), "--porcelain".into()])
        .await
        .map_err(|e| refusal(format!("Ready refused: cannot read the task tree: {e}")))?;
    let changed = status.lines().filter(|line| !line.is_empty()).count();
    if changed > 0 {
        return Err(refusal(format!(
            "Ready refused: the task tree has {changed} uncommitted change(s); commit and \
                 push them first"
        )));
    }
    let Some(branch) = branch.filter(|branch| !branch.is_empty()) else {
        return Err(refusal(format!(
            "Ready refused: the task's branch is unknown, so tree HEAD {head} cannot be \
                 checked against origin"
        )));
    };
    let refname = format!("refs/heads/{branch}");
    let listed = git(vec!["ls-remote".into(), "origin".into(), refname.clone()])
        .await
        .map_err(|e| {
            refusal(format!(
                "Ready refused: cannot read the pushed head of {branch}: {e}"
            ))
        })?;
    let pushed = listed.lines().find_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        (name == refname && hgl_ai_proto::turns::is_head(sha)).then(|| sha.to_string())
    });
    match pushed {
        Some(pushed) if pushed == head => Ok(()),
        Some(pushed) => Err(refusal(format!(
            "Ready refused: tree HEAD {head} is not the pushed head {pushed} of {branch}; \
                 push it first"
        ))),
        None => Err(refusal(format!(
            "Ready refused: branch {branch} has no pushed head (tree HEAD {head}); push it \
                 first"
        ))),
    }
}

#[cfg(test)]
#[tokio::test]
async fn ready_requires_a_clean_tree_and_its_exact_pushed_branch() {
    let head = "a".repeat(40);
    let other = "b".repeat(40);
    for (dirty, remote, allowed) in [
        (false, format!("{head}\trefs/heads/topic"), true),
        (false, format!("{head}\trefs/heads/other"), false),
        (false, format!("{other}\trefs/heads/topic"), false),
        (false, String::new(), false),
        (true, String::new(), false),
    ] {
        let remote = &remote;
        let result = require_pushed(Some("topic"), &head, |args| async move {
            if args == ["status", "--porcelain"] {
                return Ok(if dirty {
                    " M file".into()
                } else {
                    String::new()
                });
            }
            assert!(!dirty);
            assert_eq!(args, ["ls-remote", "origin", "refs/heads/topic"]);
            Ok(remote.clone())
        })
        .await;
        assert_eq!(result.is_ok(), allowed);
    }
}
