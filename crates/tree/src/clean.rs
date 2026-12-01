//! Clean-only removal of a merged task's tree (hgl-ai#538, docs/protocol.md PROTO-25, the
//! architect's amendment 2 on #538): the owning bridge removes its own idle tree when nothing
//! in it can be lost. Pull-based and local: no end note, no recorded pull request, no
//! salvage, because nothing that would need salvage is ever removed. Anything else, any
//! doubt, an error or a failed read: the tree is kept, with the reason.
//!
//! The caller holds the turn lock of the directory it names. Checked in this order, all of
//! it again on each call:
//!
//! 1. The locked directory is the tree's own path, and its `task.json` is the listed one
//!    (seat, task, `seq`, `created_at`); beside `src`, only the bridge's own entries, each
//!    of its own type ([`BRIDGE_ENTRIES`]).
//! 2. The checkout's `HEAD` and state: no merge, rebase, cherry-pick, revert or bisect in
//!    progress; `start` a full commit id. An implementor tree's `HEAD` differs from `start`
//!    (the task made commits); a review tree's is `start` (the commit it was made at).
//! 3. GitHub: an implementor tree's `HEAD` is in a merged pull request of its repository
//!    (`commits/{sha}/pulls`) whose final head is `HEAD`, or has `HEAD` as an ancestor
//!    (after fetching `refs/pull/N/head`). No branch name and no recorded pull request is
//!    consulted. A review tree's pull request (its task's number) is merged or closed.
//! 4. The checkout, read with pinned flags and no warning: no `skip-worktree` or
//!    `assume-unchanged` bit; `git status` shows nothing staged, unstaged or untracked; an
//!    ignored path only build output at its real root ([`is_build_output`]);
//!    `HEAD` unchanged since step 2.
//! 5. The record leaves `task.json` for [`REMOVING_FILE`], naming no branch: from here the
//!    directory is no tree to reuse, and a removal finished by anyone else deletes no
//!    branch. `git worktree remove` without `--force` is the last gate (refused: the record
//!    goes back). Then the local branch, only while its tip is still `HEAD` and no other
//!    live tree has it, and the bridge's entries but the record and the turn lock.
//!
//! The caller deregisters the tree only while the registry holds this tree's record, then
//! finishes with [`Trees::finish_removal`]; a removal stopped at any point is finished by
//! the next sweep or the next create, never reused as a live tree.

use std::path::Path;

use hgl_ai_proto::check_head;

use crate::{
    REMOVING_FILE, Removed, Result, TASK_FILE, TaskFile, TreeError, Trees, read_task,
    read_task_file,
};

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

/// The task directory's own entries beside `src`, the bridge's, disposable with the tree,
/// with whether each is a directory (else a regular file). Anything else, or one of
/// another type (a symlink included), keeps the tree.
pub const BRIDGE_ENTRIES: [(&str, bool); 8] = [
    ("src", true),
    (TASK_FILE, false),
    ("turn.lock", false),
    ("tmp", true),
    ("build", true),
    ("log", true),
    ("prompts", true),
    ("build-logs", true),
];

/// Build-output directories, each with the manifests that make one its tool's output root:
/// the directory counts only beside one of them (a regular file). Any other ignored path
/// keeps the tree.
const BUILD_OUTPUT: [(&str, &[&str]); 5] = [
    ("target", &["Cargo.toml"]),
    ("node_modules", &["package.json"]),
    ("dist", &["package.json", "pyproject.toml", "setup.py"]),
    (
        "build",
        &[
            "CMakeLists.txt",
            "pyproject.toml",
            "setup.py",
            "package.json",
            "build.gradle",
            "build.gradle.kts",
        ],
    ),
    (".venv", &["pyproject.toml", "setup.py", "requirements.txt"]),
];

/// Whether an ignored path, as `git status --ignored=matching` names it relative to checkout
/// `src` (a directory with a trailing `/`), is build output at its real root, checked on
/// disk, nothing followed through a symlink:
/// - a [`BUILD_OUTPUT`] directory beside one of its manifests;
/// - a `__pycache__` directory beside a `.py` file;
/// - a `.pyc` regular file beside its `.py`, or in such a `__pycache__`.
///
/// Nothing else: not a path under one of these (git names the root itself), not one named
/// so elsewhere, not a file named like a directory or the reverse.
pub fn is_build_output(src: &Path, path: &str) -> bool {
    let dir = path.ends_with('/');
    let rel = Path::new(path.trim_end_matches('/'));
    let Some(leaf) = rel.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return false;
    }
    let at = src.join(rel);
    let parent = at.parent().unwrap_or(src);
    if dir {
        if !is_dir(&at) {
            return false;
        }
        if leaf == "__pycache__" {
            return has_python(parent);
        }
        BUILD_OUTPUT
            .iter()
            .find(|(n, _)| *n == leaf)
            .is_some_and(|(_, manifests)| manifests.iter().any(|m| is_file(&parent.join(m))))
    } else {
        let Some(stem) = leaf.strip_suffix(".pyc") else {
            return false;
        };
        is_file(&at)
            && (is_file(&parent.join(format!("{stem}.py")))
                || (parent.file_name().is_some_and(|n| n == "__pycache__")
                    && is_dir(parent)
                    && parent.parent().is_some_and(has_python)))
    }
}

fn is_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

fn is_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// Whether directory `d` holds a `.py` regular file.
fn has_python(d: &Path) -> bool {
    std::fs::read_dir(d).is_ok_and(|rd| {
        rd.flatten().any(|e| {
            e.file_name().to_str().is_some_and(|n| n.ends_with(".py"))
                && e.file_type().is_ok_and(|t| t.is_file())
        })
    })
}

/// Whether `a` and `b` are the record of the same tree: the same seat, task and kind, made
/// by the same note at the same time.
fn same_tree(a: &TaskFile, b: &TaskFile) -> bool {
    (a.seat.as_str(), a.task(), a.review, a.seq, &a.created_at)
        == (b.seat.as_str(), b.task(), b.review, b.seq, &b.created_at)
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
    /// Remove the tree `listed` (its `task.json` when the trees were listed) when nothing in
    /// it can be lost (the module's rules), else keep it and say why. `locked` is the
    /// directory whose turn lock the caller holds: the tree's own path, or the tree is kept.
    /// [`Clean::Removed`] leaves the record and the turn lock for [`Trees::finish_removal`].
    pub fn remove_if_clean(
        &self,
        locked: &Path,
        listed: &TaskFile,
        gh: &dyn GitHubPulls,
    ) -> Result<Clean> {
        let (seat, task, review) = (&listed.seat, &listed.task(), listed.review);
        let dir = self.layout.task_dir(seat, task, review)?;
        let Ok(m) = std::fs::symlink_metadata(&dir) else {
            return kept("no such tree");
        };
        if !m.is_dir() {
            return kept("not a directory");
        }
        let dir = self.layout.confine_existing(&dir)?;
        // 1. The directory locked, the task file listed, and nothing of anyone else's.
        if std::fs::canonicalize(locked).ok().as_deref() != Some(dir.as_path()) {
            return kept("the locked directory is not the tree's path");
        }
        if !std::fs::symlink_metadata(dir.join(TASK_FILE)).is_ok_and(|m| m.is_file()) {
            return kept("no readable task.json");
        }
        let Ok(f) = read_task(&dir) else {
            return kept("no readable task.json");
        };
        if !same_tree(&f, listed) {
            return kept("task.json is not the listed tree's");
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
            let Some((_, is_dir)) = BRIDGE_ENTRIES.iter().find(|(n, _)| *n == name) else {
                return kept(format!("{name} beside src"));
            };
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                return kept("the task directory cannot be read");
            };
            if !(if *is_dir { m.is_dir() } else { m.is_file() }) {
                return kept(format!("{name} beside src is not the bridge's"));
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
        if check_head(start).is_err() {
            return kept("start is not a commit id");
        }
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
        // Measured while the checkout and its build output are there.
        let freed_bytes = crate::dir_size(&dir);
        // 5. The record leaves `task.json`, naming no branch: a removal finished by anyone
        // else deletes none.
        let mut record = f.clone();
        record.branch = None;
        record.local_branch = None;
        write_record(&dir, &record)?;
        let task_file = dir.join(TASK_FILE);
        std::fs::remove_file(&task_file).map_err(|e| TreeError::io(&task_file, e))?;
        // The last gate: git's own refusal of anything it would lose.
        let out = self
            .git
            .output(&clone, ["worktree", "remove", &src.to_string_lossy()]);
        let refused = match &out {
            Ok(o) if o.ok => None,
            Ok(o) => Some(first_line(&o.stderr)),
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = refused {
            // A tree again, as it was.
            crate::write_task(&dir, &f)?;
            let removing = dir.join(REMOVING_FILE);
            std::fs::remove_file(&removing).map_err(|e| TreeError::io(&removing, e))?;
            return kept(format!("git worktree remove refused: {why}"));
        }
        // The branch, while its tip is still that HEAD (everything on it is in the merge)
        // and no other live tree has it: one compare-and-delete.
        let mut local_branch = None;
        if let Some(b) = f.local().filter(|_| !review)
            && self
                .live_tree_of(&clone, &task.repo, b, Some(&dir))?
                .is_none()
        {
            let out = self.git.output(
                &clone,
                ["update-ref", "-d", &format!("refs/heads/{b}"), &head],
            )?;
            if out.ok {
                local_branch = Some(b.to_string());
            }
        }
        for (name, is_dir) in BRIDGE_ENTRIES
            .iter()
            .filter(|(n, _)| !["src", TASK_FILE, "turn.lock"].contains(n))
        {
            let p = dir.join(name);
            match std::fs::symlink_metadata(&p) {
                Ok(m) if *is_dir && m.is_dir() => std::fs::remove_dir_all(&p),
                Ok(m) if !*is_dir && m.is_file() => std::fs::remove_file(&p),
                Ok(_) => return Err(TreeError::Invalid(format!("{name} changed type"))),
                Err(_) => continue,
            }
            .map_err(|e| TreeError::io(&p, e))?;
        }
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

    /// Finish the removal of the tree `listed` once it is deregistered: only while its
    /// directory is still that tree's removal ([`REMOVING_FILE`] names it, no `task.json`)
    /// and its checkout is gone, or goes by `git worktree remove` without `--force`; then as
    /// [`Trees::remove`] resumes one. `None`: nothing done, the directory being something
    /// else now (a new tree), or its checkout refused.
    pub fn finish_removal(&self, listed: &TaskFile) -> Result<Option<Removed>> {
        let (seat, task, review) = (&listed.seat, &listed.task(), listed.review);
        let dir = self.layout.task_dir(seat, task, review)?;
        if std::fs::symlink_metadata(&dir).is_err() {
            return Ok(None);
        }
        self.layout.confine_existing(&dir)?;
        let _guard = self.lock_clone(&task.repo)?;
        if std::fs::symlink_metadata(&dir).is_err() {
            return Ok(None);
        }
        let dir = self.layout.confine_existing(&dir)?;
        if std::fs::symlink_metadata(dir.join(TASK_FILE)).is_ok()
            || !read_task_file(&dir.join(REMOVING_FILE)).is_ok_and(|r| same_tree(&r, listed))
        {
            return Ok(None);
        }
        // Stopped before the checkout went: the same last gate, never forced.
        let src = dir.join("src");
        if std::fs::symlink_metadata(&src).is_ok() {
            let Some(clone) = self
                .layout
                .clone_dir(&task.repo)
                .ok()
                .filter(|c| c.join("HEAD").is_file())
            else {
                return Ok(None);
            };
            let out = self
                .git
                .output(&clone, ["worktree", "remove", &src.to_string_lossy()])?;
            if !out.ok || std::fs::symlink_metadata(&src).is_ok() {
                return Ok(None);
            }
        }
        self.remove_locked(seat, task, review, &dir)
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
            // A warning (a directory it could not read, say) is an incomplete answer.
            .filter(|o| o.ok && o.stderr.trim().is_empty())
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
                Some(("!", path)) if is_build_output(src, path) => {}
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

/// Write `f` as the directory's [`REMOVING_FILE`], atomically.
fn write_record(dir: &Path, f: &TaskFile) -> Result<()> {
    let p = dir.join(REMOVING_FILE);
    let tmp = dir.join(format!("{REMOVING_FILE}.tmp"));
    let text = serde_json::to_string_pretty(f).map_err(|source| TreeError::Json {
        path: p.clone(),
        source,
    })?;
    std::fs::write(&tmp, text + "\n").map_err(|e| TreeError::io(&tmp, e))?;
    std::fs::rename(&tmp, &p).map_err(|e| TreeError::io(&p, e))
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

    /// Build output only at its real root, of its type (sendback 7167 on 213acbce).
    #[test]
    fn build_output_is_an_allowlist_at_real_roots() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path();
        let file = |p: &str| {
            let p = src.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        };
        let dir = |p: &str| std::fs::create_dir_all(src.join(p)).unwrap();
        for f in [
            "Cargo.toml",
            "web/package.json",
            "py/pyproject.toml",
            "py/pkg/m.py",
            "py/pkg/n.py",
            "notes/draft.md",
            "docs/index.md",
            "target/notes.md",
            "build",
            "py/pkg/n.pyc",
            "py/pkg/__pycache__/m.cpython-312.pyc",
            "py/pkg/orphan.pyc",
        ] {
            file(f);
        }
        for p in [
            "target",
            "web/node_modules",
            "web/dist",
            "web/build",
            "py/.venv",
            "py/pkg/__pycache__",
            "docs/build",
            "notes/target",
            "notes/__pycache__",
            "py/pkg/notes.pyc",
            "node_modules",
        ] {
            dir(p);
        }
        for p in [
            "target/",
            "web/node_modules/",
            "web/dist/",
            "web/build/",
            "py/.venv/",
            "py/pkg/__pycache__/",
            "py/pkg/n.pyc",
            "py/pkg/__pycache__/m.cpython-312.pyc",
        ] {
            assert!(is_build_output(src, p), "{p}");
        }
        for p in [
            "notes/draft.md",
            "draft/",
            // Not at a real root: no manifest or `.py` beside it.
            "docs/build/",
            "notes/target/",
            "notes/__pycache__/",
            "node_modules/",
            "py/pkg/orphan.pyc",
            // Under a build directory is not the root itself.
            "target/notes.md",
            // Of the wrong type, or not as named.
            "build",
            "build/",
            "web/dist",
            "py/pkg/notes.pyc/",
            "absent/target/",
            "../target/",
        ] {
            assert!(!is_build_output(src, p), "{p}");
        }
    }
}
