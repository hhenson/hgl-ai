//! Clean-only removal of a merged task's tree (hgl-ai#538, docs/protocol.md PROTO-25, the
//! architect's amendment 2 on #538): the owning bridge removes its own idle tree when nothing
//! in it can be lost. Pull-based and local: no end note, no recorded pull request, no
//! salvage, because nothing that would need salvage is ever removed. Anything else, any
//! doubt, an error or a failed read: the tree is kept, with the reason.
//!
//! The caller holds the tree's turn lock. Checked in this order, all of it again on each
//! call:
//!
//! 1. `task.json` reads and names the tree; beside `src`, only the bridge's own entries
//!    ([`BRIDGE_ENTRIES`]).
//! 2. The checkout's `HEAD` and state: no merge, rebase, cherry-pick, revert or bisect in
//!    progress. An implementor tree's `HEAD` differs from `start` (the task made commits);
//!    a review tree's is `start` (the commit it was made at).
//! 3. GitHub: an implementor tree's `HEAD` is in a merged pull request of its repository
//!    (`commits/{sha}/pulls`) whose final head is `HEAD`, or has `HEAD` as an ancestor
//!    (after fetching `refs/pull/N/head`). No branch name and no recorded pull request is
//!    consulted. A review tree's pull request (its task's number) is merged or closed.
//! 4. The checkout, read with pinned flags: no `skip-worktree` or `assume-unchanged` bit;
//!    `git status` shows nothing staged, unstaged or untracked; an ignored path only under a
//!    known build-output path ([`is_build_output`]); `HEAD` unchanged since step 2.
//! 5. `git worktree remove` without `--force` is the last gate; then the bridge's entries,
//!    the local branch when its tip is `HEAD`, and the directory.

use std::path::Path;

use hgl_ai_proto::{Seat, TaskKey, check_head};

use crate::{Removed, Result, TASK_FILE, TreeError, Trees, read_task};

/// What GitHub says of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged { head: String },
    Closed,
}

/// A pull request GitHub associates with a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pull {
    pub number: u64,
    pub merged: bool,
    /// Its final head.
    pub head: String,
}

/// GitHub's word on pull requests; `None` when it cannot tell (the tree is kept).
pub trait GitHubPulls {
    /// The pull requests of `repo` that contain commit `sha` (`commits/{sha}/pulls`).
    fn pulls_with(&self, repo: &str, sha: &str) -> Option<Vec<Pull>>;
    /// The state of pull request `pr` of `repo`.
    fn pr_state(&self, repo: &str, pr: u64) -> Option<PrState>;
}

/// Never asks: every answer unknown, every tree kept.
impl GitHubPulls for crate::stale::Unknown {
    fn pulls_with(&self, _: &str, _: &str) -> Option<Vec<Pull>> {
        None
    }
    fn pr_state(&self, _: &str, _: u64) -> Option<PrState> {
        None
    }
}

/// The task directory's own entries beside `src`: the bridge's, disposable with the tree.
pub const BRIDGE_ENTRIES: [&str; 8] = [
    "src",
    TASK_FILE,
    "turn.lock",
    "tmp",
    "build",
    "log",
    "prompts",
    "build-logs",
];

/// Directory names whose contents are build output: an ignored path under one is
/// disposable, any other ignored path keeps the tree.
const BUILD_OUTPUT: [&str; 6] = [
    "target",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "__pycache__",
];

/// Whether an ignored path (as `git status` names it, relative to the checkout) is build
/// output: under a [`BUILD_OUTPUT`] directory, or a `.pyc` file.
pub fn is_build_output(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    let mut parts: Vec<&str> = path.split('/').collect();
    let leaf = parts.pop().unwrap_or_default();
    leaf.ends_with(".pyc")
        || BUILD_OUTPUT.contains(&leaf)
        || parts.iter().any(|p| BUILD_OUTPUT.contains(p))
}

/// What the check did with a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clean {
    /// Removed: nothing in it could be lost.
    Removed(Removed),
    /// Kept, and why.
    Kept(String),
}

fn kept(why: impl Into<String>) -> Result<Clean> {
    Ok(Clean::Kept(why.into()))
}

/// Pinned for every read of the checkout: no fsmonitor or untracked cache answering for
/// the files, every untracked file shown.
const PINNED: [&str; 8] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "status.showUntrackedFiles=all",
    "-c",
    "core.quotePath=false",
];

/// Git states that mean an operation is in progress in the checkout.
const IN_PROGRESS: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];

impl Trees {
    /// Remove the seat's tree of `task` when nothing in it can be lost (the module's rules),
    /// else keep it and say why. The caller holds its turn lock.
    pub fn remove_if_clean(
        &self,
        seat: &Seat,
        task: &TaskKey,
        review: bool,
        gh: &dyn GitHubPulls,
    ) -> Result<Clean> {
        let dir = self.layout.task_dir(seat, task, review)?;
        let Ok(m) = std::fs::symlink_metadata(&dir) else {
            return kept("no such tree");
        };
        if !m.is_dir() {
            return kept("not a directory");
        }
        let dir = self.layout.confine_existing(&dir)?;
        // 1. The task file, read again here, and nothing of anyone else's beside `src`.
        if !std::fs::symlink_metadata(dir.join(TASK_FILE)).is_ok_and(|m| m.is_file()) {
            return kept("no readable task.json");
        }
        let Ok(f) = read_task(&dir) else {
            return kept("no readable task.json");
        };
        if (f.seat.as_str(), &f.task(), f.review) != (seat.as_str(), task, review) {
            return kept("task.json names another tree");
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return kept("the task directory cannot be read");
        };
        for e in entries {
            let Ok(e) = e else {
                return kept("the task directory cannot be read");
            };
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !BRIDGE_ENTRIES.contains(&name.as_ref()) {
                return kept(format!("{name} beside src"));
            }
        }
        let src = dir.join("src");
        if !std::fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) {
            return kept("no checkout");
        }
        // 2. Its HEAD, and nothing in progress.
        let head = match self.head_and_state(&src) {
            Ok(h) => h,
            Err(why) => return kept(why),
        };
        let start = f.start.trim();
        if review && !head.eq_ignore_ascii_case(start) {
            return kept("HEAD is not the commit the review tree was made at");
        }
        if !review && head.eq_ignore_ascii_case(start) {
            return kept("no commits of the task");
        }
        let Some(clone) = self
            .layout
            .clone_dir(&task.repo)
            .ok()
            .filter(|c| c.join("HEAD").is_file())
        else {
            return kept("no clone");
        };
        let _guard = self.lock_clone(&task.repo)?;
        // 3. GitHub.
        if review {
            match gh.pr_state(&task.repo, task.issue) {
                Some(PrState::Merged { .. } | PrState::Closed) => {}
                Some(PrState::Open) => {
                    return kept(format!("pull request #{} is open", task.issue));
                }
                None => return kept(format!("no answer from GitHub for #{}", task.issue)),
            }
        } else {
            let Some(pulls) = gh.pulls_with(&task.repo, &head) else {
                return kept("no answer from GitHub for HEAD");
            };
            let mut found = false;
            for p in pulls.iter().filter(|p| p.merged) {
                if p.head.eq_ignore_ascii_case(&head) || self.contains(&clone, p, &head)? {
                    found = true;
                    break;
                }
            }
            if !found {
                return kept("HEAD is in no merged pull request's final head");
            }
        }
        // 4. The checkout last.
        if let Err(why) = self.checkout_is_clean(&src, &head) {
            return kept(why);
        }
        // 5. The last gate: git's own refusal of anything it would lose.
        let out = self
            .git
            .output(&clone, ["worktree", "remove", &src.to_string_lossy()])?;
        if !out.ok {
            return kept(format!(
                "git worktree remove refused: {}",
                first_line(&out.stderr)
            ));
        }
        let freed_bytes = crate::dir_size(&dir);
        // The branch, when its tip is that HEAD: everything on it is in the merge.
        let mut local_branch = None;
        if let Some(b) = f.local().filter(|_| !review) {
            let tip = self.git.output(
                &clone,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{b}"),
                ],
            )?;
            if tip.ok && tip.stdout.trim().eq_ignore_ascii_case(&head) {
                let out = self.git.output(&clone, ["branch", "-D", b])?;
                if out.ok {
                    local_branch = Some(b.to_string());
                }
            }
        }
        for name in BRIDGE_ENTRIES.iter().filter(|n| **n != "src") {
            let p = dir.join(name);
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p),
                Ok(_) => std::fs::remove_file(&p),
                Err(_) => continue,
            }
            .map_err(|e| TreeError::io(&p, e))?;
        }
        std::fs::remove_dir(&dir).map_err(|e| TreeError::io(&dir, e))?;
        let key = hgl_ai_proto::tree_key(&self.host, seat, task, review);
        Ok(Clean::Removed(Removed {
            key,
            dir,
            branch: f.branch.clone(),
            local_branch,
            freed_bytes,
            salvage: None,
        }))
    }

    /// Whether `head` is an ancestor of pull request `p`'s final head, fetched as
    /// `refs/pull/N/head` into the clone (under its lock).
    fn contains(&self, clone: &Path, p: &Pull, head: &str) -> Result<bool> {
        if check_head(&p.head).is_err() {
            return Ok(false);
        }
        let refspec = format!("+refs/pull/{}/head:refs/hgl-ai/pull/{}", p.number, p.number);
        if !self
            .git
            .output(clone, ["fetch", "--quiet", "origin", &refspec])?
            .ok
        {
            return Ok(false);
        }
        let fetched = self.git.output(
            clone,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/hgl-ai/pull/{}", p.number),
            ],
        )?;
        if !fetched.ok || !fetched.stdout.trim().eq_ignore_ascii_case(&p.head) {
            return Ok(false);
        }
        self.git
            .check(clone, ["merge-base", "--is-ancestor", head, &p.head])
    }

    /// The checkout's `HEAD`, and that no operation is in progress. `Err` is why not.
    fn head_and_state(&self, src: &Path) -> std::result::Result<String, String> {
        let git_dir = self.pinned(src, &["rev-parse", "--absolute-git-dir"])?;
        let git_dir = Path::new(git_dir.trim());
        for state in IN_PROGRESS {
            if git_dir.join(state).exists() {
                return Err(format!("an operation is in progress ({state})"));
            }
        }
        let head = self.pinned(src, &["rev-parse", "HEAD"])?.trim().to_string();
        check_head(&head).map_err(|_| "HEAD cannot be read".to_string())?;
        Ok(head)
    }

    fn pinned(&self, src: &Path, args: &[&str]) -> std::result::Result<String, String> {
        let mut all: Vec<&str> = PINNED.to_vec();
        all.extend_from_slice(args);
        self.git
            .output(src, all)
            .ok()
            .filter(|o| o.ok)
            .map(|o| o.stdout)
            .ok_or_else(|| format!("git {} cannot be read", args.join(" ")))
    }

    /// Rule 4: the checkout read with pinned flags, at `head`. `Err` is why it is not clean.
    fn checkout_is_clean(&self, src: &Path, head: &str) -> std::result::Result<(), String> {
        // `S`: skip-worktree; a lower-case tag: assume-unchanged.
        for line in self.pinned(src, &["ls-files", "-v"])?.lines() {
            let tag = line.chars().next().unwrap_or(' ');
            if tag == 'S' || tag.is_ascii_lowercase() {
                return Err("an index entry is marked skip-worktree or assume-unchanged".into());
            }
        }
        let status = self.pinned(
            src,
            &[
                "status",
                "--porcelain=v2",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=none",
            ],
        )?;
        for line in status.lines() {
            match line.split_once(' ') {
                Some(("!", path)) if is_build_output(path) => {}
                Some(("!", path)) => return Err(format!("ignored {path} is not build output")),
                Some(("?", path)) => return Err(format!("untracked {path}")),
                _ if line.starts_with('#') => {}
                _ => return Err("uncommitted changes".into()),
            }
        }
        // Unchanged since it was read before GitHub was asked.
        let now = self.head_and_state(src)?;
        if !now.eq_ignore_ascii_case(head) {
            return Err("HEAD moved".into());
        }
        Ok(())
    }
}

fn first_line(s: &str) -> String {
    s.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_output_is_an_allowlist() {
        for p in [
            "target/",
            "a/target/debug/x",
            "node_modules/",
            "web/dist/",
            "build/",
            ".venv/",
            "pkg/__pycache__/",
            "pkg/m.pyc",
        ] {
            assert!(is_build_output(p), "{p}");
        }
        for p in [
            "notes.md",
            "draft/",
            "secrets.env",
            "targets/x",
            "a/distro/",
        ] {
            assert!(!is_build_output(p), "{p}");
        }
    }
}
