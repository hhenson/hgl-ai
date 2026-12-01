//! Clean-only removal of a merged task's tree (hgl-ai#538, docs/protocol.md PROTO-25): the
//! owning bridge removes its own idle tree when nothing in it can be lost. Pull-based and
//! local: no end note, no fence, no salvage, because nothing that would need salvage is ever
//! removed. Anything else, any doubt, an error or a failed read: the tree is kept, with the
//! reason.
//!
//! The caller holds the tree's turn lock. Checked in this order, all of it again on each
//! call:
//!
//! 1. `task.json` reads. An implementor tree records the pull request and the head the
//!    bridge pushed (`pr`, `pr_head`); a review tree is its pull request (the task's number)
//!    and the commit it was made at (`start`).
//! 2. GitHub first: the pull request is merged and its final head is the recorded head (a
//!    review tree: merged or closed).
//! 3. Beside `src`, only the bridge's own entries ([`BRIDGE_ENTRIES`]).
//! 4. The checkout last, read with pinned flags: no merge, rebase, cherry-pick, revert or
//!    bisect in progress; no `skip-worktree` or `assume-unchanged` bit; `git status` shows
//!    nothing staged, unstaged or untracked; an ignored path only under a known build-output
//!    path ([`is_build_output`]); `HEAD` is the recorded head (a review tree: `start`).
//! 5. `git worktree remove` without `--force` is the last gate; then the bridge's entries,
//!    the local branch when its tip is the merged head, and the directory.

use std::path::Path;

use hgl_ai_proto::{Seat, TaskKey};

use crate::{Removed, Result, TASK_FILE, TaskFile, TreeError, Trees, read_task};

/// What GitHub says of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged { head: String },
    Closed,
}

/// GitHub's word on a pull request; `None` when it cannot tell (the tree is kept).
pub trait PrFinal {
    fn pr_state(&self, repo: &str, pr: u64) -> Option<PrState>;
}

impl<F: Fn(&str, u64) -> Option<PrState>> PrFinal for F {
    fn pr_state(&self, repo: &str, pr: u64) -> Option<PrState> {
        self(repo, pr)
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
        gh: &dyn PrFinal,
    ) -> Result<Clean> {
        let dir = self.layout.task_dir(seat, task, review)?;
        let Ok(m) = std::fs::symlink_metadata(&dir) else {
            return kept("no such tree");
        };
        if !m.is_dir() {
            return kept("not a directory");
        }
        let dir = self.layout.confine_existing(&dir)?;
        // 1. The task file, read again here.
        let record = dir.join(TASK_FILE);
        if !std::fs::symlink_metadata(&record).is_ok_and(|m| m.is_file()) {
            return kept("no readable task.json");
        }
        let Ok(f) = read_task(&dir) else {
            return kept("no readable task.json");
        };
        if (f.seat.as_str(), &f.task(), f.review) != (seat.as_str(), task, review) {
            return kept("task.json names another tree");
        }
        let (pr, expected) = match expected_head(&f) {
            Ok(x) => x,
            Err(why) => return kept(why),
        };
        // 2. GitHub first.
        match gh.pr_state(&f.repo, pr) {
            Some(PrState::Merged { head }) if head.eq_ignore_ascii_case(&expected) || review => {}
            Some(PrState::Closed) if review => {}
            Some(PrState::Merged { .. }) => {
                return kept(format!("pull request #{pr} merged at another head"));
            }
            Some(PrState::Open) => return kept(format!("pull request #{pr} is open")),
            Some(PrState::Closed) => return kept(format!("pull request #{pr} closed unmerged")),
            None => return kept(format!("no answer from GitHub for #{pr}")),
        }
        // 3. Beside `src`: the bridge's own entries only.
        let entries = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => return kept("the task directory cannot be read"),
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
        // 4. The checkout last.
        let src = dir.join("src");
        if !std::fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) {
            return kept("no checkout");
        }
        if let Err(why) = self.checkout_is_clean(&src, &expected) {
            return kept(why);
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
        // The branch, when its tip is the merged head: everything on it is merged.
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
            if tip.ok && tip.stdout.trim().eq_ignore_ascii_case(&expected) {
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

    /// Rule 4: the checkout read with pinned flags. `Err` is why it is not clean.
    fn checkout_is_clean(&self, src: &Path, expected: &str) -> std::result::Result<(), String> {
        let git = |args: &[&str]| {
            let mut all: Vec<&str> = PINNED.to_vec();
            all.extend_from_slice(args);
            self.git
                .output(src, all)
                .ok()
                .filter(|o| o.ok)
                .map(|o| o.stdout)
                .ok_or_else(|| format!("git {} cannot be read", args.join(" ")))
        };
        let git_dir = git(&["rev-parse", "--absolute-git-dir"])?;
        let git_dir = Path::new(git_dir.trim());
        for state in IN_PROGRESS {
            if git_dir.join(state).exists() {
                return Err(format!("an operation is in progress ({state})"));
            }
        }
        // `S`: skip-worktree; a lower-case tag: assume-unchanged.
        for line in git(&["ls-files", "-v"])?.lines() {
            let tag = line.chars().next().unwrap_or(' ');
            if tag == 'S' || tag.is_ascii_lowercase() {
                return Err("an index entry is marked skip-worktree or assume-unchanged".into());
            }
        }
        let status = git(&[
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ])?;
        for line in status.lines() {
            match line.split_once(' ') {
                Some(("!", path)) if is_build_output(path) => {}
                Some(("!", path)) => return Err(format!("ignored {path} is not build output")),
                Some(("?", path)) => return Err(format!("untracked {path}")),
                _ if line.starts_with('#') => {}
                _ => return Err("uncommitted changes".into()),
            }
        }
        let head = git(&["rev-parse", "HEAD"])?;
        if !head.trim().eq_ignore_ascii_case(expected) {
            return Err("HEAD is not the recorded head".into());
        }
        Ok(())
    }
}

/// The pull request and the commit the checkout must be at: an implementor tree's
/// recorded ones; a review tree's own pull request (its task's number) and the commit it was
/// made at.
fn expected_head(f: &TaskFile) -> std::result::Result<(u64, String), &'static str> {
    if f.review {
        return Ok((f.issue, f.start.clone()));
    }
    match (f.pr, f.pr_head.as_deref()) {
        (Some(pr), Some(head)) => Ok((pr, head.to_string())),
        _ => Err("no pull request recorded"),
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
