mod checkout;
pub mod command;
mod confined;
mod evidence;
mod keep;
mod lock;
mod model;
mod place;
mod processes;
mod release;
mod reopen;
mod retire;
mod task_tree;
mod work_locks;
pub use model::*;
pub mod clean;
pub mod git;
pub mod layout;
mod remove;
mod restore;
pub mod slug;
mod stash;
mod submodule;

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use hgl_ai_kit::redact::single_line;

pub use git::Git;

pub use crate::task_tree::{Create, Removed, TaskFile};
pub use layout::Layout;

#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    #[error("{1}")]
    Refused(&'static str, String),
    #[error("path {0} escapes work_root")]
    Escape(PathBuf),
    #[error("{0}")]
    Invalid(String),
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot remove {path}, owned by uid {uid}: {detail}")]
    Remove {
        path: PathBuf,
        uid: u32,
        detail: String,
    },
    #[error("git {args} failed ({code:?}): {stderr}")]
    Git {
        args: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("{path}: {source}")]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("submodule {path}: {why}")]
    Submodule { path: String, why: String },
    #[error("a tree already exists at {0}")]
    Exists(PathBuf),
    #[error("commit {0} is not in the clone after fetching")]
    MissingCommit(String),
    #[error("{0}")]
    BranchBlocked(String),
    /// The state of a kept checkout, which stays as it was, keeps its branch from the pushed
    /// one. `files` is a sample of what stands in the way. No failed lookup is one of these:
    /// a turn that recovers gets the tree on this error alone.
    #[error("{why}")]
    RefreshBlocked {
        why: String,
        files: Vec<String>,
        omitted_files: usize,
    },
    /// Another user holds the tree. With that user, as `user.json` names it.
    #[error("{0}")]
    InUse(String, Box<serde_json::Value>),
    /// An earlier removal took the place. With the receipt of that removal, for the operator.
    #[error("{0}")]
    Gone(String, Box<serde_json::Value>),
    /// An error of a task's place, and the way past it.
    #[error("{0}")]
    Stalled(Box<TreeError>, String),
}

impl TreeError {
    /// [`TreeError::RefreshBlocked`], where it is no matter of files.
    pub(crate) fn refresh_blocked(why: impl Into<String>) -> Self {
        TreeError::RefreshBlocked {
            why: why.into(),
            files: Vec::new(),
            omitted_files: 0,
        }
    }

    pub fn io(path: &Path, source: std::io::Error) -> Self {
        TreeError::Io {
            path: path.to_path_buf(),
            source,
        }
    }
}

pub type Result<T> = std::result::Result<T, TreeError>;

pub const TASK_FILE: &str = "task.json";
/// In a salvage patch, before the path of the separate patch of its staged changes.
const STAGED_PATCH: &str = "# staged patch: ";
/// The record of a tree whose removal began: no longer a tree to reuse (its checkout may be
/// gone), kept until the removal finishes so a retry knows the branch to delete.
pub const REMOVING_FILE: &str = "task.removing.json";
/// What [`Trees::refresh_branch`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refresh {
    /// At the pushed branch, ahead of it, or never pushed.
    Current,
    /// Fast-forwarded to this pushed commit.
    Forwarded(String),
    /// Cannot advance safely. File labels are bounded, escaped and redacted for display.
    Blocked {
        why: String,
        files: Vec<String>,
        omitted_files: usize,
    },
}

enum ImplementBranch<'a> {
    Named(&'a str),
    Exact {
        branch: &'a str,
        head: &'a str,
    },
    #[cfg(all(test, feature = "integration"))]
    Fixture(Naming<'a>),
    PullRequest {
        branch: &'a str,
        pushed: &'a str,
        tracking: &'a str,
    },
}

/// A tree that exists after creation.
#[derive(Debug, Clone)]
pub struct Created {
    pub dir: PathBuf,
    pub file: TaskFile,
    pub record: TreeRecord,
    /// `true` when the tree already existed and was kept.
    pub reused: bool,
    /// The fetched PR head, when preparing a verdict turn.
    pub pushed_pr_head: Option<String>,
}

/// A task directory found on disk.
#[derive(Debug, Clone)]
pub struct LocalTree {
    pub dir: PathBuf,
    pub record: TreeRecord,
    /// `None` when `task.json` is missing or unreadable (a partial tree).
    pub file: Option<TaskFile>,
}

/// The trees of one host.
#[derive(Debug)]
pub struct Trees {
    layout: Layout,
    host: String,
    remote: Remote,
    git: git::TreeGit,
}

/// What a review tree is made of: the head, the base it merges onto and the request's stamp.
#[derive(Clone, Copy)]
struct ReviewOf<'a> {
    head: &'a str,
    base: Option<&'a str>,
    stamp: Option<&'a crate::ReviewStamp>,
    staged: Option<&'a place::Place>,
}

impl Trees {
    pub fn with(layout: Layout, host: &str, remote: &Remote, git: Git) -> Self {
        let clones = layout.root().join("clones");
        Trees {
            layout,
            host: host.to_string(),
            remote: remote.clone(),
            git: git::TreeGit { git, clones },
        }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn git(&self) -> &Git {
        &self.git.git
    }

    /// The task directory, if it holds a tree.
    pub fn existing(&self, seat: &Seat, task: &TaskKey, review: bool) -> Option<PathBuf> {
        let d = self.layout.task_dir(seat, task, review).ok()?;
        d.join(TASK_FILE).is_file().then_some(d)
    }

    /// `<work_root>/<seat>/_inbox` with its `tmp/` and `build/`.
    pub fn ensure_inbox(&self, seat: &Seat) -> Result<PathBuf> {
        let d = self.layout.inbox_dir(seat)?;
        for sub in ["tmp", "build"] {
            mkdir(&d.join(sub))?;
        }
        Ok(d)
    }

    fn create_for_checked(
        &self,
        seat: &Seat,
        task: &TaskKey,
        what: &Create,
        seq: Option<(Option<i128>, u64)>,
        source: ImplementBranch<'_>,
    ) -> Result<Created> {
        let review = matches!(what, Create::Review { .. });
        let dir = self.layout.task_dir(seat, task, review)?;
        let _guard = self.lock_clone(&task.repo)?;
        let pr = match what {
            Create::PullRequest {
                branch,
                verdict_heads,
                ..
            } => {
                check_branch(branch)?;
                let clone = self.ensure_clone(&task.repo).map_err(|_| {
                    TreeError::Invalid("could not prepare the clone for the PR branch".into())
                })?;
                let (tracking, pushed) = self.verified_tip(&clone, branch, verdict_heads)?;
                Some((clone, branch, tracking, pushed))
            }
            _ => None,
        };
        // A clean removal that stopped here (hgl-ai#538) resumes through its own gates first:
        // live again, or finished, or the create is refused with nothing removed.
        let mut converting = None;
        if std::fs::symlink_metadata(&dir).is_ok() {
            let at = self.layout.confine_existing(&dir)?;
            // A v3 read-only checkout and its future worker share one directory.
            if seat.absent() && !review && at.join(TASK_FILE).is_file() {
                converting = Some(read_task(&at)?).filter(|file| file.review);
            }
            self.check_before_replace(&at, seat, task, review || converting.is_some())?;
        }
        if converting.is_none() && dir.join(TASK_FILE).is_file() {
            if review {
                return Err(TreeError::Exists(dir));
            }
            let mut file = read_task(&dir)?;
            if let ImplementBranch::Exact { head, .. } = source {
                self.verify_checkout(&dir, &task.repo)?;
                clear_stale_index_lock(&dir.join("src"));
                let clone = self.ensure_clone(&task.repo)?;
                self.take_exact_head(&clone, &dir, &task.repo, head)?;
                let (current, old) = self.exact_move_source(&clone, &dir, &file)?;
                let local = file
                    .local()
                    .ok_or_else(|| place::invalid("missing writable branch"))?;
                let local_ref = format!("refs/heads/{local}");
                let src = dir.join("src");
                if current != head || self.head_ref(&src)?.as_deref() != Some(local_ref.as_str()) {
                    self.restore_tip(&src, &local_ref, old.as_deref(), &current, head)?;
                }
            } else {
                // A git killed in an earlier turn may have left its lock behind.
                clear_stale_index_lock(&dir.join("src"));
            }
            if let Some((clone, branch, tracking, pushed)) = &pr {
                self.refresh_supplied_branch(clone, &dir, &mut file, branch, tracking, pushed)?;
            }
            let record = self.record(&dir, &file, dir_size(&dir));
            return Ok(Created {
                dir,
                file,
                record,
                reused: true,
                pushed_pr_head: pr.map(|(_, _, _, pushed)| pushed),
            });
        }
        let clone = match &pr {
            Some((clone, ..)) => clone.clone(),
            None => self.ensure_clone(&task.repo)?,
        };
        if let Some(file) = &converting {
            if matches!(source, ImplementBranch::Exact { .. }) {
                self.exact_move_source(&clone, &dir, file)?;
            } else {
                let (_, tips) = self.pushed_heads(&clone, &task.repo, "")?;
                self.safe_to_move(&dir, file, &tips)?;
            }
        } else {
            if dir.join(REMOVING_FILE).is_file() {
                // A removal that stopped part way (hgl-ai#89): the directory is no tree, and its
                // removal is finished first. Refused again, nothing is made.
                let dir = self.layout.confine_existing(&dir)?;
                self.remove_locked(seat, task, review, &dir).map_err(|e| {
                    TreeError::Invalid(format!("finishing an earlier removal: {e}"))
                })?;
            }
            if std::fs::symlink_metadata(&dir).is_ok() {
                // A partial tree from an interrupted create: removed only while it holds nothing
                // but what a create makes (hgl-ai#538); anything else keeps it, and no tree is made.
                if let Err(why) = clean::only_bridge_entries(&dir, &clean::BRIDGE_ENTRIES) {
                    return Err(TreeError::Invalid(format!(
                        "{}: a partial tree holds {why}; the directory is kept",
                        dir.display()
                    )));
                }
                self.remove_dir(&dir)?;
            }
            // An earlier removal's note says nothing of the tree that is made now.
            keep::forget_salvage(&dir);
            self.git.run(&clone, ["worktree", "prune"])?;
            for sub in ["tmp", "build"] {
                mkdir(&dir.join(sub))?;
            }
        }
        let made = match what {
            Create::Implement { base, .. } => {
                self.add_implementor(&clone, &dir, seat, task, source, base.as_deref())
            }
            Create::PullRequest { base, .. } => {
                let (_, branch, tracking, pushed) = pr.as_ref().expect("prepared PR branch");
                self.add_implementor(
                    &clone,
                    &dir,
                    seat,
                    task,
                    ImplementBranch::PullRequest {
                        branch,
                        pushed,
                        tracking,
                    },
                    base.as_deref(),
                )
                .map_err(|_| TreeError::Invalid("could not create the PR branch checkout".into()))
            }
            Create::Review { head, base, stamp } => self.add_review(
                &clone,
                &dir,
                seat,
                task,
                ReviewOf {
                    head,
                    base: base.as_deref(),
                    stamp: stamp.as_ref(),
                    staged: None,
                },
            ),
        };
        let mut file = match made {
            Ok(f) => f,
            Err(e) if converting.is_some() => return Err(e),
            Err(e) => {
                let _ = self.remove_dir(&dir);
                let _ = self.git.run(&clone, ["worktree", "prune"]);
                return Err(e);
            }
        };
        let reused = converting.is_some();
        if let Some(old) = converting {
            file.created_at = old.created_at;
            file.sessions = old.sessions;
        }
        file.seq = seq.map(|(_, n)| n);
        file.notes_stream = seq.and_then(|(stream, _)| stream);
        file.created_stream = file.notes_stream;
        write_task(&dir, &file)?;
        let record = self.record(&dir, &file, dir_size(&dir));
        Ok(Created {
            dir,
            file,
            record,
            reused,
            pushed_pr_head: pr.map(|(_, _, _, pushed)| pushed),
        })
    }

    fn add_implementor(
        &self,
        clone: &Path,
        dir: &Path,
        seat: &Seat,
        task: &TaskKey,
        source: ImplementBranch<'_>,
        base: Option<&str>,
    ) -> Result<TaskFile> {
        let (branch, on_remote) = match &source {
            ImplementBranch::Named(name) => (
                name.to_string(),
                self.remote_heads(clone)?.iter().any(|b| b == name),
            ),
            ImplementBranch::Exact { branch, .. } => (branch.to_string(), false),
            #[cfg(all(test, feature = "integration"))]
            ImplementBranch::Fixture(naming) => self.fixture_branch(clone, task, naming)?,
            ImplementBranch::PullRequest { branch, .. } => (branch.to_string(), true),
        };
        let src = dir.join("src");
        let base_ref = if let ImplementBranch::Exact { head, .. } = source {
            self.take_exact_head(clone, dir, &task.repo, head)?;
            head.to_owned()
        } else {
            self.resolve_base(clone, base)?
        };
        // TREE-START (hgl-ai#89): the tree starts at the task head fetched now, else at the
        // base. Local state names its ref only: `<branch>`, or `<branch>@<seat>` while a live
        // tree of this host has that (hgl-ai#55), so neither moves the other's HEAD.
        let tracking = format!("refs/remotes/origin/{branch}");
        let from = if let ImplementBranch::PullRequest { pushed, .. } = source {
            // Another worktree can fetch while we hold the bridge's clone lock.
            // Start from the verified commit even if its tracking ref moves.
            pushed
        } else if on_remote {
            // A fetch that fails fails the create: the note is held (hgl-ai#89).
            self.fetch_origin(clone, Some(&format!("+refs/heads/{branch}:{tracking}")))?;
            tracking.as_str()
        } else {
            base_ref.as_str()
        };
        let own = match self.live_tree_of(clone, &task.repo, &branch, Some(dir))? {
            Some(other) => {
                let own = if seat.absent() {
                    format!("{branch}@{}", task.issue)
                } else {
                    format!("{branch}@{seat}")
                };
                tracing::info!(%branch, %own, other = %other.display(), "the branch is another live tree's; taking a local branch of its own");
                own
            }
            None => branch.clone(),
        };
        let own_ref = format!("refs/heads/{own}");
        if self.has_ref(clone, &own_ref)? {
            // A leftover ref, never adopted: what only it has is salvaged first (keyed by
            // its tip, so a retry writes nothing new), then `-B` sets it to `from` in the
            // step that makes the checkout. A held ref fails that step alone.
            let advertised;
            let origin = if seat.absent() {
                advertised = self.pushed_heads(clone, &task.repo, "")?.1;
                SalvageOrigin::Advertised(&advertised)
            } else {
                SalvageOrigin::Legacy(None)
            };
            self.save(
                clone,
                seat,
                task,
                Saved {
                    origin,
                    what: &format!("leftover branch {own}"),
                    checkout: None,
                    tips: &[own_ref],
                    diff: None,
                },
                &mut Vec::new(),
            )?;
        }
        let track = if on_remote && !matches!(source, ImplementBranch::PullRequest { .. }) {
            "--track"
        } else {
            // So a plain `git push` never targets the base branch.
            "--no-track"
        };
        if src.join(".git").is_file() {
            // Conversion or retry after checkout. Keep the worktree and its
            // output. The same branch selection and salvage apply as on add.
            let args = ["checkout", "--no-overwrite-ignore", track, "-B", &own, from];
            self.vacating(&src, &[from], submodule::Fill::Worker, || {
                self.git.run(&src, args)
            })?;
        } else {
            let args: [&std::ffi::OsStr; 7] = [
                "worktree".as_ref(),
                "add".as_ref(),
                track.as_ref(),
                "-B".as_ref(),
                own.as_ref(),
                src.as_os_str(),
                from.as_ref(),
            ];
            self.git.run(clone, args)?;
        }
        if let ImplementBranch::PullRequest { tracking, .. } = source {
            self.git
                .run(&src, ["branch", &format!("--set-upstream-to={tracking}")])?;
        }
        let local_branch = (own != branch).then_some(own);
        let start = match source {
            ImplementBranch::Exact { head, .. } => head.to_owned(),
            _ => self.rev(&src, "HEAD")?,
        };
        let main = self.rev(clone, &base_ref).ok();
        Ok(TaskFile {
            seat: seat.clone(),
            repo: task.repo.clone(),
            issue: task.issue,
            review: false,
            head: None,
            branch: Some(branch),
            base: base_ref,
            main,
            local_branch,
            start,
            created_at: crate::utc_now_stamp(),
            conflicts: Vec::new(),
            stamp: None,
            earlier_fetched: false,
            set: Vec::new(),
            sessions: BTreeMap::new(),
            seq: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            notes_stream: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
        })
    }

    fn verified_tip(
        &self,
        clone: &Path,
        branch: &str,
        verdict_heads: &[String],
    ) -> Result<(String, String)> {
        if verdict_heads.is_empty() || verdict_heads.iter().any(|h| check_head(h).is_err()) {
            return Err(TreeError::Invalid("invalid PR head".into()));
        }
        let (tracking, pushed) = self.fetch_pr_tip(clone, branch)?;
        for head in verdict_heads {
            if !pushed.eq_ignore_ascii_case(head)
                && !self
                    .git
                    .check(clone, ["merge-base", "--is-ancestor", head, &pushed])
                    .map_err(|_| TreeError::Invalid("could not check PR head ancestry".into()))?
            {
                return Err(TreeError::BranchBlocked(
                    "the pushed PR head has moved since the verdict".into(),
                ));
            }
        }

        Ok((tracking, pushed))
    }

    fn fetch_pr_tip(&self, clone: &Path, branch: &str) -> Result<(String, String)> {
        let tracking = format!("refs/remotes/origin/{branch}");
        self.fetch_origin(clone, Some(&format!("+refs/heads/{branch}:{tracking}")))
            .map_err(|_| {
                TreeError::Invalid("could not fetch the PR head branch from origin".into())
            })?;
        let pushed = self.rev(clone, &tracking).map_err(|_| {
            TreeError::Invalid("could not resolve the fetched PR head branch".into())
        })?;
        Ok((tracking, pushed))
    }

    fn refresh_supplied_branch(
        &self,
        clone: &Path,
        dir: &Path,
        file: &mut TaskFile,
        branch: &str,
        tracking: &str,
        pushed: &str,
    ) -> Result<()> {
        let src = dir.join("src");
        let failed = |_| TreeError::Invalid("could not reconcile the PR branch checkout".into());
        let on = self.head_ref(&src).map_err(failed)?;
        if on.is_none() && file.branch.as_deref() == Some(branch) {
            return self.restore_detached(dir, file, Some(pushed));
        }
        let Some(local) = on.as_deref().and_then(|on| on.strip_prefix("refs/heads/")) else {
            return Err(TreeError::refresh_blocked(
                "HEAD is detached from the task branch",
            ));
        };
        // An earlier manual recovery may already have checked out the PR branch here.
        // Keep that checkout only if it is the task's own.
        if file.local() != Some(local)
            && (local != branch
                || self
                    .live_tree_of(clone, &file.repo, local, Some(dir))
                    .map_err(failed)?
                    .is_some())
        {
            return Err(TreeError::refresh_blocked(
                "HEAD is on a different task branch",
            ));
        }
        let unchanged = file.branch.as_deref() == Some(branch) && file.local() == Some(local);
        if let Refresh::Blocked {
            why,
            files,
            omitted_files,
        } = self
            .refresh_to(&src, local, branch, pushed)
            .map_err(failed)?
        {
            return Err(TreeError::RefreshBlocked {
                why: format!("local work prevents a safe fast-forward to the PR head: {why}"),
                files,
                omitted_files,
            });
        }
        if !unchanged {
            // Keep HEAD and the local branch. If interrupted before task.json is written,
            // the same checkout can repeat the upstream change without losing any work.
            self.git
                .run(&src, ["branch", &format!("--set-upstream-to={tracking}")])
                .map_err(failed)?;
            file.branch = Some(branch.to_string());
            file.local_branch = (local != branch).then(|| local.to_string());
            write_task(dir, file)?;
        }
        Ok(())
    }

    fn add_review(
        &self,
        clone: &Path,
        dir: &Path,
        seat: &Seat,
        task: &TaskKey,
        review: ReviewOf<'_>,
    ) -> Result<TaskFile> {
        let ReviewOf {
            head,
            base,
            stamp,
            staged,
        } = review;
        crate::check_head(head).map_err(|e| TreeError::Invalid(e.to_string()))?;
        let src = dir.join("src");
        let pr_ref = format!(
            "+refs/pull/{}/head:refs/remotes/origin/pr/{}",
            task.issue, task.issue
        );
        let mut present = self.has_commit(clone, head)?;
        for spec in [pr_ref.as_str(), head] {
            if present {
                break;
            }
            // A missing PR ref can still leave the commit available by id.
            match self.fetch_origin(clone, Some(spec)) {
                Ok(()) | Err(TreeError::Git { .. }) => {}
                Err(error) => return Err(error),
            }
            present = self.has_commit(clone, head)?;
        }
        if !present {
            return Err(TreeError::MissingCommit(head.to_string()));
        }
        let earlier_fetched = stamp
            .and_then(|stamp| stamp.earlier.as_deref())
            .is_some_and(|earlier| self.fetch_earlier(clone, earlier));
        let base_ref = match base {
            Some(oid) if check_head(oid).is_ok() => oid.to_owned(),
            _ => self.resolve_base(clone, base)?,
        };
        let main = self.rev(clone, &base_ref)?;
        let args: [&std::ffi::OsStr; 5] = [
            "worktree".as_ref(),
            "add".as_ref(),
            "--detach".as_ref(),
            src.as_os_str(),
            main.as_ref(),
        ];
        if src.join(".git").exists() {
            let args = [
                "checkout",
                "--quiet",
                "--detach",
                "--no-overwrite-ignore",
                &main,
            ];
            self.vacating(&src, &[&main, head], submodule::Fill::Copy, || {
                self.git.run(&src, args)
            })?;
        } else {
            self.git.run(clone, args)?;
        }
        if self.rev(&src, "HEAD")? != main {
            return Err(TreeError::Invalid(
                "wrong checkout after worktree add".into(),
            ));
        }
        let mut conflicts = Vec::new();
        if let Some(place) = staged {
            // HEAD is now on main, so replacing the previous proof is safe.
            // A stop after the fast-forward can precede even task.json.
            if place.suffix.is_none() {
                place.keep_head(head)?;
            }
            self.git
                .run(&src, ["--no-replace-objects", "merge", "--ff-only", head])?;
        } else if main != head {
            let msg = format!("Review merge of {} onto {}", &head[..12], &main[..12]);
            let args = [
                "-c",
                "commit.gpgsign=false",
                "-c",
                "merge.ff=true",
                "merge",
                "--no-edit",
                "-m",
                &msg,
                head,
            ];
            let merged = self.git.output_env(
                &src,
                args,
                &[
                    ("GIT_AUTHOR_NAME", OsStr::new("Tree")),
                    ("GIT_COMMITTER_NAME", OsStr::new("Tree")),
                    ("GIT_AUTHOR_EMAIL", OsStr::new("tree@example.invalid")),
                    ("GIT_COMMITTER_EMAIL", OsStr::new("tree@example.invalid")),
                ],
            )?;
            if !merged.ok {
                let unmerged = self
                    .git
                    .run_bytes_env(&src, ["diff", "--name-only", "-z", "--diff-filter=U"], &[])
                    .unwrap_or_default();
                conflicts = nul_paths(&unmerged)
                    .map(|path| String::from_utf8_lossy(path).into_owned())
                    .collect();
                if conflicts.is_empty() {
                    let why = merged
                        .stderr
                        .lines()
                        .chain(merged.stdout.lines())
                        .find(|l| !l.trim().is_empty());
                    conflicts.push(format!(
                        "(merge failed: {})",
                        why.unwrap_or("no message").trim()
                    ));
                }
                let _ = self.git.output(&src, ["merge", "--abort"])?;
                self.git
                    .run(&src, ["checkout", "--quiet", "--force", "--detach", head])?;
            }
        }
        let start = self.rev(&src, "HEAD")?;
        Ok(TaskFile {
            seat: seat.clone(),
            repo: task.repo.clone(),
            issue: task.issue,
            review: true,
            head: Some(head.to_string()),
            branch: None,
            base: base_ref,
            main: Some(main),
            start,
            created_at: crate::utc_now_stamp(),
            conflicts,
            stamp: stamp.cloned(),
            earlier_fetched,
            set: Vec::new(),
            sessions: BTreeMap::new(),
            seq: None,
            families: Vec::new(),
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            notes_stream: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
            local_branch: None,
        })
    }

    /// Have the review request's earlier head in the clone, so `git diff <earlier> <head>`
    /// runs in the tree with no fetch (hgl-ai#1798). A commit the remote no longer serves
    /// (a force-push) is not an error: the review is told it is gone.
    fn fetch_earlier(&self, clone: &Path, earlier: &str) -> bool {
        if crate::check_head(earlier).is_err() {
            return false;
        }
        if !self.has_commit(clone, earlier).unwrap_or(false) {
            let _ = self.fetch_origin(clone, Some(earlier));
        }
        self.has_commit(clone, earlier).unwrap_or(false)
    }

    /// Whether the checkout is still on this task record's local branch.
    pub fn checkout_matches(&self, dir: &Path, file: &TaskFile) -> Result<bool> {
        let Some(local) = file.local() else {
            return Ok(false);
        };
        let out = self.git.output(
            &dir.join("src"),
            ["symbolic-ref", "--quiet", "--short", "HEAD"],
        )?;
        if out.ok {
            return Ok(out.stdout.trim() == local);
        }
        if out.code == Some(1) {
            return Ok(false);
        }
        Err(TreeError::Invalid("could not read checkout branch".into()))
    }

    /// The checked-out task branch when it differs from the recorded local branch.
    pub fn adoption_candidate(&self, dir: &Path, file: &TaskFile) -> Result<Option<String>> {
        if file.review {
            return Ok(None);
        }
        let out = self.git.output(
            &dir.join("src"),
            ["symbolic-ref", "--quiet", "--short", "HEAD"],
        )?;
        if !out.ok {
            return if out.code == Some(1) {
                Ok(None)
            } else {
                Err(TreeError::Invalid("could not read checkout branch".into()))
            };
        }
        let branch = out.stdout.trim();
        if file.local() == Some(branch) || crate::check_branch(branch).is_err() {
            return Ok(None);
        }
        Ok(Some(branch.to_string()))
    }

    /// Adopt only if the checkout and the freshly fetched origin ref still match the PR.
    pub fn adopt_branch(
        &self,
        dir: &Path,
        file: &mut TaskFile,
        branch: &str,
        head: &str,
    ) -> Result<bool> {
        crate::check_head(head).map_err(|_| TreeError::Invalid("invalid PR head".into()))?;
        self.adopt(dir, file, branch, Some(head))
    }

    /// Follow the checkout to its own branch once the recorded one is done (hgl-ai#1094): the
    /// caller has seen the recorded branch's PR merged. Only a branch named for this task and
    /// pushed to origin, with a clean checkout that fast-forwards to the push, is followed.
    pub fn follow_branch(&self, dir: &Path, file: &mut TaskFile, branch: &str) -> Result<bool> {
        if !self.names_task(branch, file.issue) {
            return Ok(false);
        }
        self.adopt(dir, file, branch, None)
    }

    /// Turn end (hgl-ai#1859): register the branch the turn moved to, with no PR proof.
    /// Only a branch named for this task, checked out clean at exactly its pushed head;
    /// `None` when the checkout is on no such branch. Another branch stays for
    /// `set-branch`: a branch a turn only looked at must not become its push target.
    pub fn register_pushed_branch(
        &self,
        dir: &Path,
        file: &mut TaskFile,
    ) -> Result<Option<String>> {
        let Some(branch) = self.adoption_candidate(dir, file)? else {
            return Ok(None);
        };
        if !self.names_task(&branch, file.issue) {
            return Ok(None);
        }
        let head = self.rev(&dir.join("src"), "HEAD")?;
        Ok(self
            .adopt(dir, file, &branch, Some(&head))?
            .then_some(branch))
    }

    fn names_task(&self, branch: &str, issue: u64) -> bool {
        slug::branch_starts(&self.remote.branch_prefix, issue)
            .iter()
            .any(|start| branch.starts_with(start))
    }

    /// `hgl-ai tree set-branch`: the operator names the branch the checkout is on. No PR
    /// proof and no task-name check; the branch must be on origin and the checkout clean.
    /// Naming the registered branch also restores a safely pushed detached checkout.
    pub fn set_branch(&self, dir: &Path, file: &mut TaskFile, branch: &str) -> Result<()> {
        crate::check_branch(branch)
            .map_err(|_| TreeError::Invalid("invalid branch name".into()))?;
        if file.review {
            return Err(TreeError::Invalid("a review tree has no branch".into()));
        }
        let on = self
            .git
            .output(&dir.join("src"), ["symbolic-ref", "--quiet", "HEAD"])?;
        let current = on.stdout.trim().strip_prefix("refs/heads/");
        if file.branch.as_deref() == Some(branch) {
            if on.code == Some(1) {
                let _guard = self.lock_clone(&file.repo)?;
                return self.restore_detached(dir, file, None);
            }
            if on.ok && current == file.local() {
                return Ok(());
            }
        }
        if !on.ok || current != Some(branch) {
            return Err(TreeError::BranchBlocked(format!(
                "the checkout is not on {}",
                refresh_label(branch)
            )));
        }
        if file.local() == Some(branch) {
            return Ok(());
        }
        if self.adopt(dir, file, branch, None)? {
            return Ok(());
        }
        Err(TreeError::BranchBlocked(format!(
            "{} is not on origin, or the checkout has changes or cannot be brought to it",
            refresh_label(branch)
        )))
    }

    /// `expected`: the head a PR proof named, which the fetched tip must equal. With none,
    /// the proof is the caller's, and a branch origin lacks is not adopted.
    fn adopt(
        &self,
        dir: &Path,
        file: &mut TaskFile,
        branch: &str,
        expected: Option<&str>,
    ) -> Result<bool> {
        let _guard = self.lock_clone(&file.repo)?;
        if self.adoption_candidate(dir, file)?.as_deref() != Some(branch) {
            return Ok(false);
        }
        let clone = self.ensure_clone(&file.repo)?;
        let (tracking, pushed) = match (self.fetch_pr_tip(&clone, branch), expected) {
            (Ok(tip), _) => tip,
            (Err(_), None) => return Ok(false),
            (Err(e), Some(_)) => return Err(e),
        };
        if expected.is_some_and(|head| !pushed.eq_ignore_ascii_case(head)) {
            return Err(TreeError::BranchBlocked(
                "the pushed PR head has moved since the lookup".into(),
            ));
        }
        let src = dir.join("src");
        if !self
            .git
            .run_bytes_env(
                &src,
                ["status", "--porcelain=v1", "-z", "--untracked-files=all"],
                &[],
            )?
            .is_empty()
        {
            return Ok(false);
        }
        match self.refresh_to(&src, branch, branch, &pushed)? {
            Refresh::Blocked { .. } => return Ok(false),
            Refresh::Current | Refresh::Forwarded(_) => {}
        }
        self.git
            .run(&src, ["branch", &format!("--set-upstream-to={tracking}")])?;
        file.branch = Some(branch.to_string());
        file.local_branch = None;
        file.start = pushed;
        write_task(dir, file)?;
        Ok(true)
    }

    /// Remove the task's tree (PROTO-14): salvage, worktree, branch, directory. The caller
    /// deregisters `Removed::key`. `None` when there is no such tree.
    pub fn remove(&self, seat: &Seat, task: &TaskKey, review: bool) -> Result<Option<Removed>> {
        self.remove_generation(seat, task, review, None)
    }

    /// Salvage only the displaced generation. A newer assignment may already
    /// have reused this directory. Check and remove under the same clone lock.
    pub fn remove_generation(
        &self,
        seat: &Seat,
        task: &TaskKey,
        review: bool,
        generation: Option<(&str, Option<u64>, Option<u64>)>,
    ) -> Result<Option<Removed>> {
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
        // A stopped clean removal resumes first, and only a readable record of this tree is
        // removed (hgl-ai#538): anything else at `task.json` keeps the directory.
        self.check_before_replace(&dir, seat, task, review)?;
        if std::fs::symlink_metadata(&dir).is_err() {
            return Ok(None);
        }
        if let Some(generation) = generation {
            let file = read_task(&dir).or_else(|_| read_task_file(&dir.join(REMOVING_FILE)))?;
            if (file.created_at.as_str(), file.seq, file.handoff_seq) != generation {
                return Ok(None);
            }
        }
        self.remove_locked(seat, task, review, &dir)
    }

    /// [`Trees::remove`] under the clone's lock, of the confined `dir`. It may resume one
    /// interrupted earlier (only [`REMOVING_FILE`] left): the salvage was written then.
    fn remove_locked(
        &self,
        seat: &Seat,
        task: &TaskKey,
        review: bool,
        dir: &Path,
    ) -> Result<Option<Removed>> {
        let dir = dir.to_path_buf();
        let record = dir.join(TASK_FILE);
        let removing = dir.join(REMOVING_FILE);
        // A record that cannot be read gives up neither a branch nor a file.
        let own = keep::set_aside_record(&dir);
        let marked = own.is_some();
        let noted = keep::saved_legacy(&dir);
        let resumed = !record.is_file() && (marked || noted.is_some());
        if resumed && !marked && !keep::no_source(&dir) {
            return Err(TreeError::Invalid(format!(
                "{}: files are left there that an earlier removal may not have saved; the tree is kept",
                dir.display()
            )));
        }
        let known = noted.as_ref().map(|noted| noted.file.clone());
        let file = read_task(&dir).ok().or(own).or(known);
        let freed_bytes = dir_size(&dir);
        let src = dir.join("src");
        let clone = self
            .layout
            .clone_dir(&task.repo)
            .ok()
            .filter(|c| c.join("HEAD").is_file());
        let again = noted.is_some();
        let mut salvage = noted.and_then(|noted| noted.salvage);
        let checkout = src.join(".git").exists();
        // The recorded local branch goes with the tree unless another live tree has it now
        // (checked out, or named in its `task.json`): it took it over after an interrupted
        // removal (hgl-ai#89), and keeps it.
        let local = file.as_ref().and_then(|f| f.local()).map(str::to_string);
        // It stays with the note alone: only the tree's own record gives it up.
        let local = local.filter(|_| record.is_file() || marked);
        let taken = match (&clone, &local) {
            (Some(c), Some(b)) => self.live_tree_of(c, &task.repo, b, Some(&dir))?,
            _ => None,
        };
        let deleted = local.as_ref().filter(|_| taken.is_none());
        // Salvage first, or nothing (hgl-ai#538): a checkout whose files salvage cannot read
        // (its worktree metadata missing or broken, or no `.git` at all) and that holds
        // anything besides `.git` is kept, and the removal fails, to be reported and tried
        // again; never deleted unsalvaged.
        if !resumed && src.is_dir() {
            let holds_files = std::fs::read_dir(&src)
                .map(|rd| rd.flatten().any(|e| e.file_name() != ".git"))
                .unwrap_or(true);
            if holds_files && !(checkout && self.git.checkout_git_dir(&src)?.is_some()) {
                return Err(TreeError::Invalid(format!(
                    "{}: its files cannot be salvaged (no readable worktree metadata); the tree is kept",
                    src.display()
                )));
            }
        }
        if !resumed {
            // A git killed with the turn may have left its lock; salvage reads through an
            // index of its own either way. Its `HEAD` and the branch it deletes, detached
            // or not: every commit origin lacks.
            let tips: Vec<String> = deleted.iter().map(|b| format!("refs/heads/{b}")).collect();
            if checkout && self.git.checkout_git_dir(&src)?.is_some() {
                clear_stale_index_lock(&src);
                self.keep_submodule_work(&src)?;
                if self.has_modules(&src)? {
                    // Salvage saves no ignored file, and nothing of a submodule.
                    self.head_and_state(&src)
                        .and_then(|head| self.check_changes(&src, &head, true))
                        .map_err(|e| {
                            TreeError::BranchBlocked(format!("{}; the tree is kept", e.why()))
                        })?;
                }
                let made = file.as_ref().map(|f| f.start.as_str());
                let origin = SalvageOrigin::Legacy(made);
                salvage = self.salvage_tree(seat, task, &dir, &tips, origin, &mut Vec::new())?;
            } else if let Some(c) = &clone {
                if checkout {
                    tracing::warn!(src = %src.display(), "worktree metadata unavailable; its uncommitted changes are not salvaged");
                }
                let made = file.as_ref().map(|f| f.start.as_str());
                let what = "a tree with no checkout";
                let s = Saved {
                    origin: SalvageOrigin::Legacy(made),
                    what,
                    checkout: None,
                    tips: &tips,
                    diff: None,
                };
                salvage = self.save(c, seat, task, s, &mut Vec::new())?;
            }
        }
        // Once salvaged, and before anything removes the checkout, the record leaves
        // `task.json`: a removal that stops after this leaves no tree to reuse, and the
        // next create finishes it first (hgl-ai#89). A rename that fails leaves the tree
        // whole.
        let set_aside = record.is_file();
        if set_aside {
            // A retry can no longer make the salvage, but still names it.
            if let Some(file) = &file {
                keep::note_salvage(&dir, salvage.as_deref(), file, false)?;
            }
            std::fs::rename(&record, &removing).map_err(|e| {
                keep::forget_salvage(&dir);
                TreeError::io(&removing, e)
            })?;
        }
        if (set_aside || marked && again)
            && let Some(file) = &file
        {
            keep::note_salvage(&dir, salvage.as_deref(), file, true)?;
        }
        if checkout && let Some(clone) = &clone {
            let args: [&std::ffi::OsStr; 4] = [
                "worktree".as_ref(),
                "remove".as_ref(),
                "--force".as_ref(),
                src.as_os_str(),
            ];
            let _ = self.git.output(clone, args)?;
        }
        // The branch goes before the directory: a refused deletion leaves the record, so
        // the owed removal can try it again.
        match std::fs::symlink_metadata(&src) {
            // Never followed: only the link goes.
            Ok(m) if m.file_type().is_symlink() => {
                std::fs::remove_file(&src).map_err(|e| TreeError::io(&src, e))?
            }
            Ok(_) => self.remove_dir(&src)?,
            Err(_) => {}
        }
        let branch = file.as_ref().and_then(|f| f.branch.clone());
        let mut local_branch = None;
        if let (Some(b), Some(t)) = (&local, &taken) {
            tracing::info!(branch = %b, by = %t.display(), "the local branch is another tree's now; kept");
        }
        if let Some(clone) = &clone {
            let _ = self.git.output(clone, ["worktree", "prune"])?;
            if let Some(b) = deleted
                && self.has_ref(clone, format!("refs/heads/{b}"))?
            {
                let out = self.git.output(clone, ["branch", "-D", b])?;
                if !out.ok {
                    let kept = salvage
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|n| format!("; salvage kept: {}", n.to_string_lossy()))
                        .unwrap_or_default();
                    return Err(TreeError::Invalid(format!(
                        "deleting local branch {b}: {}{kept}",
                        out.stderr.trim()
                    )));
                }
                local_branch = Some(b.to_string());
            }
        }
        self.remove_dir(&dir)?;
        keep::forget_salvage(&dir);
        let key = crate::tree_key(&self.host, seat, task, review);
        Ok(Some(Removed {
            key,
            dir,
            branch,
            local_branch,
            freed_bytes,
            salvage,
        }))
    }

    /// Salvage a tree being removed: its uncommitted changes (untracked files included),
    /// and every commit of its `HEAD` and of `tips` (the branch the removal deletes) that
    /// origin lacks ([`Trees::save`]). `None` when there is nothing. `written` gets each patch
    /// once it is there, the separate one of its staged changes too, also where a later step
    /// fails.
    fn salvage_tree(
        &self,
        seat: &Seat,
        task: &TaskKey,
        dir: &Path,
        tips: &[String],
        origin: SalvageOrigin<'_>,
        written: &mut Vec<PathBuf>,
    ) -> Result<Option<PathBuf>> {
        let src = &dir.join("src");
        let checkout = self.checkout_head(src)?;
        // Read-only on the tree's own index: no optional locks, and the untracked files are
        // added to a copy of it, so a held or stale `index.lock` cannot stop the salvage.
        let status = self.git.run_bytes_env(
            src,
            [
                "--no-optional-locks",
                "status",
                "--porcelain",
                "-z",
                "--untracked-files=all",
            ],
            &[],
        )?;
        let diff = if status.is_empty() {
            None
        } else {
            let base = checkout.as_deref().ok_or_else(|| {
                TreeError::Invalid("cannot salvage uncommitted changes on an unborn branch".into())
            })?;
            let tmp = clean::scratch_dir(dir)?;
            let scratch = tempfile::tempdir_in(&tmp).map_err(|e| TreeError::io(&tmp, e))?;
            let index = scratch.path().join("salvage.index");
            if let Some(own) = git_dir(src)
                .map(|g| g.join("index"))
                .filter(|i| i.is_file())
            {
                std::fs::copy(&own, &index).map_err(|e| TreeError::io(&own, e))?;
            }
            let env = [("GIT_INDEX_FILE", index.as_os_str())];
            let diffed = self
                .git
                .run_env(src, ["add", "--all", "--intent-to-add"], &env)
                .and_then(|_| {
                    let mut args = vec!["diff", "--binary"];
                    if matches!(origin, SalvageOrigin::Advertised(_)) {
                        args.extend(["--no-ext-diff", "--no-textconv"]);
                    }
                    args.extend([base, "--"]);
                    self.git.run_bytes_env(src, args, &env)
                });
            let _ = std::fs::remove_file(&index);
            let mut diff = diffed?;
            if matches!(origin, SalvageOrigin::Advertised(_)) {
                // A worktree diff can omit a staged version that was then
                // changed again, even when the file now matches HEAD.
                let staged = self.git.run_bytes_env(
                    src,
                    [
                        "diff",
                        "--cached",
                        "--binary",
                        "--no-ext-diff",
                        "--no-textconv",
                        base,
                        "--",
                    ],
                    &[],
                )?;
                if !staged.is_empty() && staged != diff {
                    let now = crate::utc_now_stamp();
                    let mut patch = format!("# hgl-ai salvage of {seat} {}#{} at {now}\n# staged changes against {base}\n", task.repo, task.issue).into_bytes();
                    patch.extend(staged);
                    let path = self.write_salvage(seat, task, &now, patch, None, written)?;
                    let mut both = format!("{STAGED_PATCH}{}\n", path.display()).into_bytes();
                    both.extend(diff);
                    diff = both;
                    written.push(path);
                }
                if diff.is_empty() {
                    return Err(TreeError::Invalid(
                        "changes could not be captured in a patch".into(),
                    ));
                }
            }
            Some(diff)
        };
        let what = "a tree being removed";
        let s = Saved {
            origin,
            what,
            checkout: checkout.as_deref(),
            tips,
            diff,
        };
        let patch = self.save(src, seat, task, s, written)?;
        written.extend(patch.clone());
        Ok(patch)
    }

    /// The one salvage (PROTO-14, hgl-ai#89), before anything deletes or resets a ref: every
    /// commit reachable from `HEAD` (when the checkout has a commit) or `tips` (full
    /// `refs/heads/<name>`) that origin lacks (and that is not `made`), and `diff`, the
    /// uncommitted changes ([`Saved`]). The commits are kept whole, merges included, in a git bundle beside the patch (same name, `.bundle`); the patch shows
    /// them (`format-patch`, which leaves merges out) and the diff. Keyed by content: a try
    /// that finds the same writes nothing new. `None` when there is nothing. `written` is as
    /// in [`Trees::write_salvage`].
    fn save(
        &self,
        cwd: &Path,
        seat: &Seat,
        task: &TaskKey,
        saved: Saved<'_>,
        written: &mut Vec<PathBuf>,
    ) -> Result<Option<PathBuf>> {
        let Saved {
            what,
            checkout,
            tips,
            diff,
            origin,
        } = saved;
        // Commits on origin, and those the tree was made at (a review tree's own merge).
        let mut not = vec!["--not".to_string()];
        // V3 overrides use live advertised tips. A tracking ref can outlive its
        // remote branch, which would silently omit private work from a bundle.
        let made = match origin {
            SalvageOrigin::Advertised(tips) => {
                not.extend_from_slice(tips);
                None
            }
            SalvageOrigin::Legacy(made) => {
                not.push("--remotes=origin".to_owned());
                made
            }
        };
        let origin = not.clone();
        if let Some(m) = made.filter(|m| !m.is_empty())
            && self.has_commit(cwd, m)?
        {
            not.push(m.to_string());
        }
        // Fail closed (hgl-ai#89): a tip is absent only on an exact lookup's word, and
        // any error reading one stops the salvage, and so the reset or deletion after it.
        let count = |args: Vec<String>| -> Result<usize> {
            let out = self.git.run(cwd, &args)?;
            out.trim().parse::<usize>().map_err(|_| {
                TreeError::Invalid(format!(
                    "git {}: not a count: {}",
                    args.join(" "),
                    out.trim()
                ))
            })
        };
        let candidates = checkout
            .map(|oid| ("HEAD", Some(oid)))
            .into_iter()
            .chain(tips.iter().map(|tip| (tip.as_str(), None)));
        let mut kept = Vec::new();
        let mut named = Vec::new();
        for (t, oid) in candidates {
            if kept.contains(&t) {
                continue;
            }
            let at = match oid {
                Some(oid) => oid.to_owned(),
                None if self.has_ref(cwd, t)? => self.rev(cwd, t)?,
                None => continue,
            };
            let mut rl = vec!["rev-list".to_string(), "--count".into(), t.to_owned()];
            rl.extend(not.iter().cloned());
            if count(rl)? > 0 {
                named.push(format!("{t} {at}"));
                kept.push(t);
            }
        }
        if kept.is_empty() && diff.is_none() {
            return Ok(None);
        }
        // `made` only decides whether there is anything to keep: once there is, the bundle
        // holds every commit origin lacks, the tree's own start included, so it needs
        // nothing but origin to be read (hgl-ai#89).
        let range: Vec<String> = kept.iter().map(|&t| t.to_owned()).chain(origin).collect();
        let commits = if kept.is_empty() {
            0
        } else {
            let mut rl = vec!["rev-list".to_string(), "--count".into()];
            rl.extend(range.iter().cloned());
            count(rl)?
        };
        let now = crate::utc_now_stamp();
        let mut patch = format!(
            "# hgl-ai salvage of {seat} {}#{} at {now}\n# {what}; tips: {}; unpushed commits: {commits}; uncommitted changes: {}\n",
            task.repo,
            task.issue,
            if named.is_empty() { "none".to_string() } else { named.join(", ") },
            if diff.is_some() { "yes" } else { "no" }
        )
        .into_bytes();
        if diff.is_some()
            && let Some(oid) = checkout
        {
            patch.extend(format!("# checkout: {oid}\n").as_bytes());
        }
        if commits > 0 {
            patch.extend(b"# the commits, merges whole: the .bundle of the same name\n");
            let mut fp = vec![
                "format-patch".to_string(),
                "--stdout".into(),
                "--binary".into(),
            ];
            fp.extend(range.iter().cloned());
            patch.extend(self.git.run_bytes_env(cwd, &fp, &[])?);
        }
        if let Some(d) = diff {
            patch.extend(d);
        }
        let bundle = |path: &Path| -> Result<()> {
            let mut args = vec![
                std::ffi::OsString::from("bundle"),
                "create".into(),
                "--quiet".into(),
                path.as_os_str().to_owned(),
            ];
            args.extend(range.iter().map(std::ffi::OsString::from));
            self.git.run(cwd, &args).map(|_| ())
        };
        let bundle: Option<BundleTo<'_>> = if commits > 0 { Some(&bundle) } else { None };
        let path = self.write_salvage(seat, task, &now, patch, bundle, written)?;
        tracing::info!(%what, salvage = %path.display(), "salvaged");
        Ok(Some(path))
    }

    /// Write `patch` (its first line names the seat, task and `now`) under
    /// `<work_root>/salvage/`, with the bundle `bundle` writes beside it, unless a patch of
    /// this seat and task already says the same (its bundle was written with it).
    /// After a failure `written` gets each file of this call that could not be deleted again.
    fn write_salvage(
        &self,
        seat: &Seat,
        task: &TaskKey,
        now: &str,
        patch: Vec<u8>,
        bundle: Option<BundleTo<'_>>,
        written: &mut Vec<PathBuf>,
    ) -> Result<PathBuf> {
        let dir = self.layout.salvage_dir();
        place::real_dir(&dir)?;
        mkdir(&dir)?;
        // A removal tried again before it could finish (hgl-ai#89) finds the same changes:
        // the patch already written stands. All but the first line (its time) compared.
        let who = format!(
            "# hgl-ai salvage of {seat} {}#{} at ",
            task.repo, task.issue
        );
        let body = |p: &[u8]| -> Option<Vec<u8>> {
            let nl = p.iter().position(|b| *b == b'\n')?;
            p.starts_with(who.as_bytes()).then(|| p[nl..].to_vec())
        };
        let ours = body(&patch);
        let prefix = format!("{seat}-{}-{}-", task.repo, task.issue);
        for e in read_dir(&dir)? {
            let name = e.file_name().to_string_lossy().into_owned();
            if !(name.starts_with(&prefix) && name.ends_with(".patch")) {
                continue;
            }
            let p = e.path();
            if std::fs::read(&p).ok().as_deref().and_then(body) == ours
                && (bundle.is_none() || p.with_extension("bundle").is_file())
            {
                return Ok(p);
            }
        }
        let stem = format!("{seat}-{}-{}-{now}", task.repo, task.issue);
        let mut path = dir.join(format!("{stem}.patch"));
        let mut n = 2;
        while path.exists() || path.with_extension("bundle").exists() {
            path = dir.join(format!("{stem}-{n}.patch"));
            n += 1;
        }
        // The bundle first: a patch is there only with its bundle.
        if let Some(b) = bundle {
            b(&path.with_extension("bundle"))?;
        }
        std::fs::write(&path, patch).map_err(|e| {
            // A retry takes new names. What stays, as on a disk that is read-only now, is told.
            for left in [path.clone(), path.with_extension("bundle")] {
                if std::fs::remove_file(&left)
                    .is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound)
                {
                    written.push(left);
                }
            }
            TreeError::io(&path, e)
        })?;
        Ok(path)
    }

    /// Every task directory under `work_root`: its seat, task, kind and path.
    fn task_dirs(&self) -> Result<Vec<(Seat, TaskKey, bool, PathBuf)>> {
        let mut out = Vec::new();
        for seat_ent in read_dir(self.layout.root())? {
            let Ok(seat) = Seat::new(seat_ent.file_name().to_string_lossy().into_owned()) else {
                continue;
            };
            if !seat_ent
                .file_type()
                .map_err(|e| TreeError::io(&seat_ent.path(), e))?
                .is_dir()
                || self.layout.seat_dir(&seat).is_err()
            {
                continue;
            }
            for ent in read_dir(&seat_ent.path())? {
                let name = ent.file_name().to_string_lossy().into_owned();
                let Some((task, review)) = layout::parse_task_dir_name(&name) else {
                    continue;
                };
                let dir = ent.path();
                if ent
                    .file_type()
                    .map_err(|e| TreeError::io(&dir, e))?
                    .is_dir()
                {
                    out.push((seat.clone(), task, review, dir));
                }
            }
        }
        Ok(out)
    }

    /// A live tree of this host that has local branch `name` of `repo`'s clone: checked
    /// out, or named in an implementor tree's `task.json` (a detached one included).
    /// `except` is a task directory left out.
    fn live_tree_of(
        &self,
        clone: &Path,
        repo: &str,
        name: &str,
        except: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        let args = ["worktree", "list", "--porcelain", "-z"];
        let out = self.git.run_bytes_env(clone, args, &[])?;
        let want = format!("branch refs/heads/{name}");
        let mut at: Option<PathBuf> = None;
        for line in nul_paths(&out) {
            if let Some(p) = line.strip_prefix(b"worktree ") {
                at = Some(PathBuf::from(OsStr::from_bytes(p)));
            } else if line == want.as_bytes()
                && let Some(p) = at.as_ref().filter(|p| p.exists())
                && !except.is_some_and(|e| p.starts_with(e))
            {
                return Ok(Some(p.clone()));
            }
        }
        let mut dirs = self.task_dirs()?;
        let places = self.layout.root().join(".tasks");
        if places.try_exists().map_err(|e| TreeError::io(&places, e))? {
            for ent in read_dir(&places)? {
                if ent
                    .file_type()
                    .map_err(|e| TreeError::io(&places, e))?
                    .is_dir()
                    && !ent.file_name().as_encoded_bytes().starts_with(b".")
                {
                    let dir = ent.path().join(ent.file_name());
                    if let Ok(f) = read_task(&dir)
                        && f.repo == repo
                    {
                        dirs.push((Seat::default(), f.task(), false, dir));
                    }
                }
            }
        }
        for (_, _, review, dir) in dirs {
            if review || except.is_some_and(|e| e == dir) {
                continue;
            }
            if let Ok(f) = read_task(&dir)
                && f.repo == repo
                && f.local() == Some(name)
            {
                return Ok(Some(dir));
            }
        }
        Ok(None)
    }

    /// Every task directory under `work_root`, with its measured size.
    pub fn list(&self) -> Result<Vec<LocalTree>> {
        let mut out = self.unmeasured()?;
        for tree in &mut out {
            tree.record.size_bytes = dir_size(&tree.dir);
        }
        Ok(out)
    }

    /// [`Trees::list`] without the walk: each `size_bytes` is 0.
    pub(crate) fn unmeasured(&self) -> Result<Vec<LocalTree>> {
        let mut out = Vec::new();
        for (seat, task, review, dir) in self.task_dirs()? {
            let file = read_task(&dir)
                .ok()
                .filter(|f| f.seat == seat && f.task() == task && f.review == review);
            let record = match &file {
                Some(f) => self.record(&dir, f, 0),
                None => TreeRecord {
                    host: self.host.clone(),
                    seat: seat.clone(),
                    task,
                    review,
                    path: dir.display().to_string(),
                    branch: None,
                    created_at: mtime_stamp(&dir),
                    size_bytes: 0,
                    families: Vec::new(),
                    class: None,
                    class_seq: None,
                    class_stream: None,
                    created_stream: None,
                    notes_stream: None,
                    handoff_seq: None,
                    assign_seq: None,
                    assign_done_stream: None,
                    assign_done_seq: None,
                    sequence_start: None,
                    seq: None,
                },
            };
            out.push(LocalTree { dir, record, file });
        }
        out.sort_by_key(|t| t.record.key());
        Ok(out)
    }

    /// The local listing record of a task directory.
    pub fn record(&self, dir: &Path, f: &TaskFile, size_bytes: u64) -> TreeRecord {
        TreeRecord {
            host: self.host.clone(),
            seat: f.seat.clone(),
            task: f.task(),
            review: f.review,
            path: dir.display().to_string(),
            branch: f.branch.clone(),
            created_at: f.created_at.clone(),
            size_bytes,
            families: f.families.clone(),
            class: f.class.clone(),
            class_seq: f.class_seq,
            class_stream: f.class_stream,
            created_stream: f.created_stream,
            seq: f.seq,
            notes_stream: f.notes_stream,
            handoff_seq: f.handoff_seq,
            assign_seq: f.assign_seq,
            assign_done_stream: f.assign_done_stream,
            assign_done_seq: f.assign_done_seq,
            sequence_start: f.sequence_start.clone(),
        }
    }

    /// The check before every turn of an implementor tree (TREE-START, hgl-ai#89): `HEAD`
    /// is on the tree's recorded local branch, and the task head fetched now is an ancestor
    /// of it. A seat the task moved to in between may have pushed (hgl-ai#55): the branch is
    /// fast-forwarded when behind, keeping uncommitted changes. A safely pushed detached
    /// checkout is restored. An unsafe or other `HEAD`,
    /// a change of the tree's own in a file the pushed commits change, or a branch diverged
    /// from the pushed one is left as it is and `Blocked`: a turn would run on a stale tree.
    pub fn refresh_branch(&self, dir: &Path, f: &TaskFile) -> Result<Refresh> {
        let Some(branch) = f.branch.as_deref().filter(|_| !f.review) else {
            return Ok(Refresh::Current);
        };
        let _guard = self.lock_clone(&f.repo)?;
        let src = dir.join("src");
        clear_stale_index_lock(&src);
        let local = f.local().unwrap_or(branch);
        let Some(on) = self.head_ref(&src)? else {
            return match self.restore_detached(dir, f, None) {
                Ok(()) => Ok(Refresh::Current),
                Err(TreeError::RefreshBlocked {
                    why,
                    files,
                    omitted_files,
                }) => Ok(Refresh::Blocked {
                    why,
                    files,
                    omitted_files,
                }),
                Err(e) => Err(e),
            };
        };
        if !on.strip_prefix("refs/heads/").is_some_and(|b| b == local) {
            let local = refresh_label(local);
            return Ok(Refresh::Blocked {
                why: match on.strip_prefix("refs/heads/") {
                    Some(b) => format!(
                        "HEAD is on branch {}, not the tree's own {local}",
                        refresh_label(b)
                    ),
                    None => format!("HEAD is detached, not on the tree's own branch {local}"),
                },
                files: Vec::new(),
                omitted_files: 0,
            });
        }
        let tracking = format!("refs/remotes/origin/{branch}");
        let clone = self.ensure_clone(&f.repo)?;
        // ls-remote's pattern can also match a suffix of another ref. Only the full
        // branch name counts. A listing or fetch error holds the notes.
        let heads = format!("refs/heads/{branch}");
        let listed = self
            .git
            .run_bytes_env(&clone, ["ls-remote", "origin", &heads], &[])?;
        if !listed
            .split(|&b| b == b'\n')
            .filter_map(|line| line.splitn(2, |&b| b == b'\t').nth(1))
            .any(|name| name == heads.as_bytes())
        {
            return Ok(Refresh::Current);
        }
        self.fetch_origin(&clone, Some(&format!("+{heads}:{tracking}")))?;
        self.refresh_to(&src, local, branch, &self.rev(&src, &tracking)?)
    }

    /// The ref that `HEAD` names, `None` where it is detached. A failed read is neither.
    fn head_ref(&self, src: &Path) -> Result<Option<String>> {
        let on = self.git.output(src, ["symbolic-ref", "--quiet", "HEAD"])?;
        match on.code {
            Some(0) => Ok(Some(on.stdout.trim().to_string())),
            Some(1) => Ok(None),
            code => Err(TreeError::Git {
                args: "symbolic-ref --quiet HEAD".into(),
                code,
                stderr: on.stderr.trim().to_string(),
            }),
        }
    }

    fn refresh_to(&self, src: &Path, local: &str, branch: &str, pushed: &str) -> Result<Refresh> {
        let head = self.rev(src, "HEAD")?;
        let is_ancestor = |a: &str, b: &str| -> Result<bool> {
            let out = self
                .git
                .output(src, ["merge-base", "--is-ancestor", a, b])?;
            match out.code {
                Some(0) => Ok(true),
                Some(1) => Ok(false),
                code => Err(TreeError::Git {
                    args: format!("merge-base --is-ancestor {a} {b}"),
                    code,
                    stderr: out.stderr.trim().to_string(),
                }),
            }
        };
        if head == pushed || is_ancestor(pushed, &head)? {
            return Ok(Refresh::Current);
        }
        // NUL-delimited, so a path git would quote compares as the bytes it is (hgl-ai#89).
        let changed = |from: &str, to: &str| -> Result<Vec<Vec<u8>>> {
            let out = self.git.run_bytes_env(
                src,
                ["diff", "--name-only", "--no-renames", "-z", from, to],
                &[],
            )?;
            Ok(nul_paths(&out).map(<[u8]>::to_vec).collect())
        };
        let theirs = changed(&head, pushed)?;
        if !is_ancestor(&head, pushed)? {
            let found = self.git.output(src, ["merge-base", &head, pushed])?;
            let (ours, theirs) = match (found.code, found.stdout.trim()) {
                (Some(0), base) => (changed(base, &head)?, changed(base, pushed)?),
                // No common ancestor, as after a push of another root: all that differs.
                (Some(1), "") => (theirs.clone(), theirs),
                (code, _) => {
                    return Err(TreeError::Git {
                        args: format!("merge-base {head} {pushed}"),
                        code,
                        stderr: found.stderr.trim().to_string(),
                    });
                }
            };
            let (files, omitted_files) = colliding(ours.iter().map(Vec::as_slice), &theirs);
            return Ok(Refresh::Blocked {
                why: format!(
                    "branch {} has diverged from origin/{}",
                    refresh_label(local),
                    refresh_label(branch)
                ),
                files,
                omitted_files,
            });
        }
        // With -uall, --ignored lists individual files in ignored directories, so a
        // pushed sibling of an ignored file can still be checked out.
        let status = self.git.run_bytes_env(
            src,
            [
                "status",
                "--porcelain",
                "--no-renames",
                "--ignored",
                "-uall",
                "-z",
            ],
            &[],
        )?;
        let mut dirty: Vec<_> = nul_paths(&status)
            .filter_map(|e| Some((e.first()?, e.get(3..)?)))
            .filter(|(_, p)| !p.is_empty())
            .collect();
        if self.has_modules(src)? {
            // A submodule that waits for its pin is no edit: it follows after the merge. A
            // staged pin is one, wherever the submodule itself stands.
            let mut edits = Vec::new();
            for (index, path) in dirty {
                let waits = matches!(index, b' ' | b'?' | b'!')
                    && theirs.iter().any(|p| collides(path, p))
                    && match std::str::from_utf8(path) {
                        Ok(p) => self.left_alone(src, p.trim_end_matches('/'))?,
                        Err(_) => false,
                    };
                if !waits {
                    edits.push((index, path));
                }
            }
            dirty = edits;
        }
        let (files, omitted_files) = colliding(dirty.into_iter().map(|(_, path)| path), &theirs);
        if !files.is_empty() {
            return Ok(Refresh::Blocked {
                why: format!(
                    "uncommitted changes in files the pushed origin/{} changes",
                    refresh_label(branch)
                ),
                files,
                omitted_files,
            });
        }
        let args = [
            "merge",
            "--ff-only",
            "--no-overwrite-ignore",
            "--quiet",
            pushed,
        ];
        // Whether Git itself refused the move, and no step before it failed.
        let mut refused = false;
        let moved = self.vacating(src, &[pushed], submodule::Fill::Worker, || {
            let merged = self.git.run(src, args);
            refused = matches!(merged, Err(TreeError::Git { .. }));
            merged
        });
        if let Err(e) = moved {
            // Git moves no checkout whose merge or rebase has not ended.
            if refused && let Ok(Some(state)) = self.operation(src) {
                return Ok(Refresh::Blocked {
                    why: clean::in_progress(state),
                    files: Vec::new(),
                    omitted_files: 0,
                });
            }
            return Err(e);
        }
        Ok(Refresh::Forwarded(pushed.to_string()))
    }

    /// Lock a clone before inspecting or changing it, including its initialization.
    fn lock_clone(&self, repo: &str) -> Result<CloneLock> {
        let clone = self.layout.clone_dir(repo)?;
        let locks = crate::work_locks::ensure(self.layout.root())
            .map_err(|e| TreeError::io(&crate::work_locks::path(self.layout.root()), e))?;
        let mut name = format!("{}.lock", clone.file_name().unwrap().to_string_lossy());
        if crate::work_locks::is_turn_lock(&name) {
            // Repository names cannot start with a dot. Keep the namespaces disjoint.
            name.insert(0, '.');
        }
        let path = locks.join(name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| TreeError::io(&path, e))?;
        loop {
            match file.lock() {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(TreeError::io(&path, e)),
            }
        }
        Ok(CloneLock(file))
    }

    /// `<work_root>/clones/<repo>`: a bare repository with `origin`, fetched now.
    fn ensure_clone(&self, repo: &str) -> Result<PathBuf> {
        let clone = self.layout.clone_dir(repo)?;
        place::real_dir(&clone)?;
        let url = self.remote.clone_url_for(repo);
        if !clone.join("HEAD").is_file() {
            mkdir(&clone)?;
            // The guard of the shared stash knows this storage alone, whatever a login's
            // configuration prefers.
            self.git.run_env(
                &clone,
                ["init", "--quiet", "--bare"],
                &[("GIT_DEFAULT_REF_FORMAT", OsStr::new("files"))],
            )?;
        }
        // A shared clone whose `core.bare` is not a boolean (hgl-ai#1078) is refused
        // before any use: git would read its working tree from the wrong place.
        let bare = self
            .git
            .output(&clone, ["config", "--type=bool", "--get", "core.bare"])?;
        if !bare.ok || bare.stdout.trim() != "true" {
            return Err(TreeError::Invalid(format!(
                "clone {} is not a bare repository: core.bare is not the boolean true",
                clone.display()
            )));
        }
        if self.git.check(&clone, ["remote", "get-url", "origin"])? {
            self.git
                .run(&clone, ["remote", "set-url", "origin", &url])?;
        } else {
            self.git.run(&clone, ["remote", "add", "origin", &url])?;
        }
        // No `--prune`: a merged branch deleted upstream keeps its tracking ref, so its
        // pushed commits do not look unpushed at removal.
        self.fetch_origin(&clone, None)?;
        Ok(clone)
    }

    /// A worktree can fetch or push outside the clone lock, which a sandboxed turn cannot take.
    /// Git runs with LC_ALL=C and reports a ref moved or locked by the other command on
    /// stderr alone: its exit code and `--porcelain` give no reason.
    fn fetch_origin(&self, clone: &Path, refspec: Option<&str>) -> Result<()> {
        let mut retries = 3;
        loop {
            let args = ["fetch", "--quiet", "origin"].into_iter().chain(refspec);
            match self.git.run(clone, args) {
                Ok(_) => return Ok(()),
                Err(TreeError::Git { stderr, .. })
                    if retries > 0 && stderr.lines().any(ref_contended) =>
                {
                    retries -= 1;
                    #[cfg(not(test))]
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn remote_heads(&self, clone: &Path) -> Result<Vec<String>> {
        let tips = self.remote_tips(clone)?;
        Ok(tips.into_iter().map(|(_, branch)| branch).collect())
    }

    /// Each branch on origin, after the commit that it stands at.
    fn remote_tips(&self, clone: &Path) -> Result<Vec<(String, String)>> {
        let out = self.git.run(clone, ["ls-remote", "--heads", "origin"])?;
        Ok(out
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .filter_map(|(tip, r)| Some((tip.to_string(), r.strip_prefix("refs/heads/")?.into())))
            .collect())
    }

    /// `origin/<base>` when the remote has that branch, else `base` as a commit; default `origin/main`.
    fn resolve_base(&self, clone: &Path, base: Option<&str>) -> Result<String> {
        let base = base.unwrap_or("main");
        let remote = format!("origin/{base}");
        if self.git.check(
            clone,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/remotes/{remote}"),
            ],
        )? {
            return Ok(remote);
        }
        if self.has_commit(clone, base)? {
            return Ok(base.to_string());
        }
        Err(TreeError::Invalid(format!(
            "base {base:?} is neither a branch of origin nor a commit"
        )))
    }

    /// Whether the full ref name `name` exists, by an exact lookup (`show-ref --exists`:
    /// 0 present, 2 absent). Anything else, a ref store that cannot be read included, is an
    /// error, never "absent" (hgl-ai#89): a listing can come back empty and successful.
    fn has_ref(&self, cwd: &Path, name: impl AsRef<OsStr>) -> Result<bool> {
        let name = name.as_ref();
        let out = self
            .git
            .output(cwd, [OsStr::new("show-ref"), OsStr::new("--exists"), name])?;
        match out.code {
            Some(0) => Ok(true),
            Some(2) => Ok(false),
            code => Err(TreeError::Git {
                args: format!("show-ref --exists {}", name.to_string_lossy()),
                code,
                stderr: out.stderr.trim().to_string(),
            }),
        }
    }

    /// A checkout has no tip only if its symbolic HEAD's target is confirmed absent.
    fn checkout_head(&self, cwd: &Path) -> Result<Option<String>> {
        let args = ["symbolic-ref", "--quiet", "--no-recurse", "HEAD"];
        let target = match self.git.run_bytes_env(cwd, args, &[]) {
            Ok(target) => target,
            Err(TreeError::Git { code: Some(1), .. }) => return self.rev(cwd, "HEAD").map(Some),
            Err(err) => return Err(err),
        };
        let target = target.trim_ascii_end();
        #[cfg(unix)]
        let target = OsStr::from_bytes(target);
        #[cfg(not(unix))]
        let target = OsStr::new(
            std::str::from_utf8(target)
                .map_err(|_| TreeError::Invalid("invalid symbolic HEAD target encoding".into()))?,
        );
        if !self.has_ref(cwd, target)? {
            return Ok(None);
        }
        self.rev(cwd, target).map(Some)
    }

    fn has_commit(&self, cwd: &Path, rev: &str) -> Result<bool> {
        self.git
            .check(cwd, ["cat-file", "-e", &format!("{rev}^{{commit}}")])
    }

    fn rev(&self, cwd: &Path, rev: impl AsRef<OsStr>) -> Result<String> {
        let mut commit = rev.as_ref().to_os_string();
        commit.push("^{commit}");
        Ok(self
            .git
            .run(
                cwd,
                [OsStr::new("rev-parse"), OsStr::new("--verify"), &commit],
            )?
            .trim()
            .to_string())
    }

    fn remove_dir(&self, dir: &Path) -> Result<()> {
        remove::remove_dir(&self.layout, dir)
    }
}

/// Whether this line of a fetch says that another command moved or holds a ref here. The
/// wording depends on Git's version. A line of the remote starts with `remote: ` and is no match.
fn ref_contended(line: &str) -> bool {
    line.starts_with("error: cannot lock ref ")
        || line.starts_with("fatal: cannot lock ref ")
        || (line.starts_with("error: fetching ref ")
            && line.ends_with(" failed: incorrect old value provided"))
}

/// Explicit unlock also releases the lock when a child inherited the open file description.
struct CloneLock(std::fs::File);

impl Drop for CloneLock {
    fn drop(&mut self) {
        if let Err(e) = self.0.unlock() {
            tracing::warn!("unlocking clone: {e}");
        }
    }
}

/// V2 uses tracking refs and the checkout's starting commit. V3 uses
/// the same advertised tips for the whole preflight and every bundle.
enum SalvageOrigin<'a> {
    Legacy(Option<&'a str>),
    Advertised(&'a [String]),
}

struct Saved<'a> {
    origin: SalvageOrigin<'a>,
    what: &'a str,
    checkout: Option<&'a str>,
    tips: &'a [String],
    diff: Option<Vec<u8>>,
}

/// Writes a salvage bundle to the path given.
type BundleTo<'a> = &'a dyn Fn(&Path) -> Result<()>;

/// The paths of NUL-delimited git output (`-z`).
fn nul_paths(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|b| *b == 0).filter(|p| !p.is_empty())
}

/// Whether two repository paths are one path, or one is a directory holding the other:
/// either way a checkout of one runs into the other.
fn collides(a: &[u8], b: &[u8]) -> bool {
    // Status can represent an embedded Git repository as a single directory entry.
    let a = a.strip_suffix(b"/").unwrap_or(a);
    let b = b.strip_suffix(b"/").unwrap_or(b);
    let under = |a: &[u8], b: &[u8]| a.len() > b.len() && a.starts_with(b) && a[b.len()] == b'/';
    a == b || under(a, b) || under(b, a)
}

/// How many paths a sample of files names.
const MAX_FILES: usize = 8;

fn refresh_label(text: &str) -> String {
    single_line(text, 128)
}

/// A sample of distinct colliding paths in Git's order, and the number omitted.
fn colliding<'a>(ours: impl Iterator<Item = &'a [u8]>, theirs: &[Vec<u8>]) -> (Vec<String>, usize) {
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for path in ours {
        if theirs.iter().any(|p| collides(path, p)) && seen.insert(path) && files.len() < MAX_FILES
        {
            files.push(refresh_label(&String::from_utf8_lossy(path)));
        }
    }
    let omitted = seen.len() - files.len();
    (files, omitted)
}

fn git_dir(src: &Path) -> Option<PathBuf> {
    // A FIFO there would hold the caller, and the locks that it has.
    let text = read_regular(&src.join(".git")).ok()?;
    // As Git reads it: a name can end with a space.
    let text = text.trim_end_matches(['\n', '\r']);
    let p = PathBuf::from(text.strip_prefix("gitdir: ")?);
    Some(if p.is_absolute() { p } else { src.join(p) })
}

/// Remove the worktree's `index.lock` when no process has it open: a git killed with its
/// turn left it, and every later git command in the tree would fail on it.
pub fn clear_stale_index_lock(src: &Path) -> bool {
    let Some(lock) = git_dir(src).map(|g| g.join("index.lock")) else {
        return false;
    };
    clear_stale_lock(&lock)
}

/// Remove a Git lock when the probe finds no holder, or when the probe is
/// inconclusive and the lock has reached the age guard.
pub(crate) fn clear_stale_lock(lock: &Path) -> bool {
    let lock = lock.to_path_buf();
    let Ok(meta) = std::fs::metadata(&lock) else {
        return false;
    };
    if held_open(&lock, &meta) {
        tracing::info!(lock = %lock.display(), "kept a git lock that may still be held");
        return false;
    }
    match std::fs::remove_file(&lock) {
        Ok(()) => {
            tracing::warn!(lock = %lock.display(), "removed a stale git lock");
            true
        }
        Err(e) => {
            tracing::warn!(lock = %lock.display(), "removing a stale git lock: {e}");
            false
        }
    }
}

/// Whether some process has `path` open: `/proc` on Linux, `lsof` elsewhere; unknown
/// counts as held unless the file is older than an hour.
fn held_open(path: &Path, meta: &std::fs::Metadata) -> bool {
    #[cfg(target_os = "linux")]
    let state = {
        let _ = path;
        command::probe_linux_git_lock(meta)
    };
    #[cfg(not(target_os = "linux"))]
    let state = {
        use command::GitLockState;
        let run = |program: &str| {
            std::process::Command::new(program)
                .arg("-t")
                .arg("--")
                .arg(path)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output()
                .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        };
        let probe = || {
            #[cfg(target_os = "macos")]
            {
                run("/usr/sbin/lsof").or_else(|_| run("lsof"))
            }
            #[cfg(not(target_os = "macos"))]
            {
                run("lsof")
            }
        };
        match probe() {
            Ok(true) => GitLockState::Held,
            Ok(false) => GitLockState::Stale,
            Err(_) => GitLockState::Unknown,
        }
    };
    held_open_or_age(state, meta.modified().ok().and_then(|t| t.elapsed().ok()))
}

const GIT_LOCK_AGE_GUARD: std::time::Duration = std::time::Duration::from_secs(3600);

fn held_open_or_age(state: command::GitLockState, age: Option<std::time::Duration>) -> bool {
    match state {
        command::GitLockState::Held => true,
        command::GitLockState::Stale => false,
        command::GitLockState::Unknown => age.is_none_or(|age| age < GIT_LOCK_AGE_GUARD),
    }
}

pub fn read_task(dir: &Path) -> Result<TaskFile> {
    read_task_file(&dir.join(TASK_FILE))
}

/// Read a tree record, including one set aside by an interrupted removal.
pub fn read_task_or_removing(dir: &Path) -> Result<TaskFile> {
    match std::fs::symlink_metadata(dir.join(TASK_FILE)) {
        Ok(_) => read_task(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            read_task_file(&dir.join(REMOVING_FILE))
        }
        Err(source) => Err(TreeError::Io {
            path: dir.join(TASK_FILE),
            source,
        }),
    }
}

/// Read `p` as a regular file: never through a symlink, never waiting on a FIFO, at most
/// 1 MiB.
pub(crate) fn read_regular(p: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    open_regular(p)?.take(1 << 20).read_to_string(&mut text)?;
    Ok(text)
}

/// The most that a record of a place holds. A removal bounds what it lists far below that,
/// so the openings of a task never fill it.
pub(crate) const RECORD_BYTES: u64 = 64 << 20;

/// [`read_regular`] for a record of a place, which names saved work: whole or an error.
pub(crate) fn read_record(p: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    open_regular(p)?
        .take(RECORD_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > RECORD_BYTES {
        return Err(std::io::Error::other("larger than any record of tree"));
    }
    Ok(text)
}

/// Open a regular file, and never wait for one that is none.
fn open_regular(p: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = opts.open(p)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(f)
}

fn read_task_file(p: &Path) -> Result<TaskFile> {
    let p = p.to_path_buf();
    // Nonblocking and regular only (hgl-ai#538): a FIFO or symlink at a record never stalls
    // a listing, nor reads as one.
    let text = read_regular(&p).map_err(|e| TreeError::io(&p, e))?;
    serde_json::from_str(&text).map_err(|source| TreeError::Json { path: p, source })
}

/// Write `task.json` atomically.
pub fn write_task(dir: &Path, f: &TaskFile) -> Result<()> {
    clean::write_fresh(dir, TASK_FILE, f)
}

/// Bytes under `p`, not following symlinks; unreadable entries count as 0.
pub fn dir_size(p: &Path) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if !m.is_dir() {
        return m.len();
    }
    let mut total = 0;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total += m.len();
            }
        }
    }
    total
}

/// A tree's size and that of its own `build` directory, in one walk. No figure
/// for the second where `build` is absent, a link or not a directory.
pub(crate) fn tree_sizes(dir: &Path) -> (u64, Option<u64>) {
    let (mut total, mut build) = (0, None);
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let bytes = dir_size(&e.path());
        total += bytes;
        if e.file_name() == "build" && e.file_type().is_ok_and(|t| t.is_dir()) {
            build = Some(bytes);
        }
    }
    (total, build)
}

fn mkdir(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p).map_err(|e| TreeError::io(p, e))
}

fn read_dir(p: &Path) -> Result<Vec<std::fs::DirEntry>> {
    match std::fs::read_dir(p) {
        Ok(rd) => Ok(rd.flatten().collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(TreeError::io(p, e)),
    }
}

fn mtime_stamp(p: &Path) -> String {
    let t = std::fs::metadata(p)
        .and_then(|m| m.modified())
        .map(chrono::DateTime::<chrono::Utc>::from);
    t.map(crate::utc_stamp)
        .unwrap_or_else(|_| crate::utc_now_stamp())
}

/// Helpers for tests here and in the bridge: a local "remote" with a `main` branch.
#[doc(hidden)]
pub mod testing {
    use std::path::{Path, PathBuf};

    use crate::Git;

    pub const IDENTITY: [&str; 6] = [
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ];

    /// A git runner isolated from the user's configuration, with its empty config in `dir`.
    pub fn git(dir: &Path) -> Git {
        let cfg = dir.join("gitconfig");
        std::fs::write(&cfg, "").unwrap();
        Git::isolated(&cfg)
    }

    /// `<dir>/<repo>.git` (bare, branch `main` with one commit) and its seed checkout `<dir>/<repo>-seed`.
    pub fn remote(git: &Git, dir: &Path, repo: &str) -> (PathBuf, PathBuf) {
        let bare = dir.join(format!("{repo}.git"));
        let seed = dir.join(format!("{repo}-seed"));
        std::fs::create_dir_all(&bare).unwrap();
        git.run(&bare, ["init", "--quiet", "--bare", "-b", "main"])
            .unwrap();
        git.run(
            dir,
            [
                "clone".as_ref(),
                "--quiet".as_ref(),
                bare.as_os_str(),
                seed.as_os_str(),
            ],
        )
        .unwrap();
        git.run(&seed, ["checkout", "--quiet", "-b", "main"])
            .unwrap();
        commit(git, &seed, "README", "hello\n", "initial");
        git.run(&seed, ["push", "--quiet", "origin", "main"])
            .unwrap();
        (bare, seed)
    }

    /// Write `file` and commit it in `repo`; returns the new HEAD.
    pub fn commit(git: &Git, repo: &Path, file: &str, text: &str, msg: &str) -> String {
        std::fs::write(repo.join(file), text).unwrap();
        git.run(repo, ["add", file]).unwrap();
        let mut args = IDENTITY.to_vec();
        args.extend(["commit", "--quiet", "-m", msg]);
        git.run(repo, args).unwrap();
        git.run(repo, ["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }
}

crate::integration_items! {
    #[cfg(all(test, feature = "integration"))]
    #[path = "../integration/repository.rs"]
    mod integration;
}
#[cfg(all(test, feature = "integration"))]
mod legacy_fixture;
#[cfg(all(test, feature = "integration"))]
use legacy_fixture::Naming;

#[cfg(test)]
mod openings;
#[cfg(test)]
mod scripted;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_lock_probe_keeps_lock_when_age_is_unavailable() {
        assert!(held_open_or_age(command::GitLockState::Unknown, None));
    }
}

include!("../../../ci/v3-unit.rs");
