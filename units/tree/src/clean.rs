//! V2 removal journal for legacy trees and pinned Git checks shared with v3.
use std::path::Path;

use crate::check_head;

use crate::{Removed, Result, TASK_FILE, TaskFile, TreeError, Trees, read_regular, read_task};

/// The record of a clean removal under way, in place of `task.json`: the tree's record and
/// the `HEAD` the removal verified. Only this module reads it; a create or a report resumes
/// it through the same gates ([`Trees::resume_clean`]).
pub const CLEANING_FILE: &str = "task.cleaning.json";

/// What [`CLEANING_FILE`] holds.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Cleaning {
    task: TaskFile,
    head: String,
}

/// The task directory's own entries beside `src`, the bridge's, disposable with the tree,
/// with whether each is a directory (else a regular file). Anything else, or one of
/// another type (a symlink or a FIFO included), keeps the tree.
pub const BRIDGE_ENTRIES: [(&str, bool); 12] = [
    ("src", true),
    (TASK_FILE, false),
    ("turn.lock", false),
    ("undo", true),
    ("work.json", false),
    ("work.lock", false),
    ("tmp", true),
    ("build", true),
    ("log", true),
    ("prompts", true),
    ("build-logs", true),
    (CLEANING_FILE, false),
];

/// What a removed tree's directory holds until its last step.
const LAST_ENTRIES: [(&str, bool); 2] = [("turn.lock", false), (CLEANING_FILE, false)];

/// The name prefix of a task directory retired by its last step: hidden, and no task
/// directory's name, so neither a listing nor a create ever takes it for a tree.
pub const RETIRED: &str = ".retired.";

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
/// - a `__pycache__` directory holding only regular `.pyc` files, each of a `.py` beside it;
/// - a `.pyc` regular file beside its own `.py`, or in a `__pycache__` beside its module's.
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
            return cache_of_sources(&at);
        }
        BUILD_OUTPUT
            .iter()
            .find(|(n, _)| *n == leaf)
            .is_some_and(|(_, manifests)| manifests.iter().any(|m| is_file(&parent.join(m))))
    } else {
        let Some(stem) = leaf.strip_suffix(".pyc") else {
            return false;
        };
        if !is_file(&at) {
            return false;
        }
        if parent.file_name().is_some_and(|n| n == "__pycache__") {
            // In a cache: the bytecode of its own module's source, beside the cache.
            is_dir(parent) && parent.parent().is_some_and(|d| has_source(d, leaf))
        } else {
            is_file(&parent.join(format!("{stem}.py")))
        }
    }
}

fn is_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

fn is_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// Whether `name`, a file in a `__pycache__` beside `dir` (`<module>.<tag>[.opt-N].pyc`),
/// is the bytecode of a regular source `dir/<module>.py`. Parsed from the right: the
/// optional optimization level, then the interpreter tag; the whole rest is the module, dots
/// and all (`widget.preview.cpython-312.pyc` is `widget.preview.py`'s). A name that does not
/// parse so is not.
fn has_source(dir: &Path, name: &str) -> bool {
    let Some(rest) = name.strip_suffix(".pyc") else {
        return false;
    };
    let rest = match rest.rsplit_once('.') {
        Some((r, opt))
            if opt
                .strip_prefix("opt-")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            r
        }
        _ => rest,
    };
    let Some((module, tag)) = rest.rsplit_once('.') else {
        return false;
    };
    let tag_ok = tag.starts_with(|c: char| c.is_ascii_lowercase())
        && tag.bytes().any(|b| b.is_ascii_digit())
        && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    !module.is_empty() && tag_ok && is_file(&dir.join(format!("{module}.py")))
}

/// Whether nothing is at `p`: only a "not found", never another error.
fn absent(p: &Path) -> bool {
    matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Whether the `__pycache__` directory `cache` holds only bytecode of sources beside it:
/// regular `.pyc` files, each with its own `.py`. Anything else keeps the tree.
fn cache_of_sources(cache: &Path) -> bool {
    let Some(dir) = cache.parent() else {
        return false;
    };
    std::fs::read_dir(cache).is_ok_and(|mut rd| {
        rd.all(|e| {
            e.is_ok_and(|e| {
                e.file_type().is_ok_and(|t| t.is_file())
                    && e.file_name().to_str().is_some_and(|n| has_source(dir, n))
            })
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
// Returned once per tree and pass; never stored.
#[allow(clippy::large_enum_variant)]
pub enum Clean {
    /// Removed: nothing in it could be lost. With the record removed, for the caller's
    /// deregistration and [`Trees::finish_removal`].
    Removed(Removed, TaskFile),
    /// Kept, and why.
    Kept(String),
}

fn kept(why: impl Into<String>) -> Result<Clean> {
    Ok(Clean::Kept(why.into()))
}

/// Pinned for every read of the checkout: no fsmonitor or untracked cache answering for
/// the files, every untracked file shown. Paths are read with `-z`: without it Git quotes
/// a name that has a quote, a control character or a backslash.
const PINNED: [&str; 6] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "status.showUntrackedFiles=all",
];

/// Git states that mean an operation is in progress in the checkout.
pub(super) const IN_PROGRESS: [&str; 7] = [
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
];

/// Why a checkout is not known to be clean, or where it should be.
#[derive(Debug)]
pub(crate) enum Unclean {
    /// Its own state, which was read.
    Found(String),
    /// It could not be read: nothing is known of it.
    Unread(String),
}

pub(crate) type Judged<T> = std::result::Result<T, Unclean>;

impl Unclean {
    pub(crate) fn why(self) -> String {
        match self {
            Self::Found(why) | Self::Unread(why) => why,
        }
    }

    /// Of the submodule `label`.
    pub(crate) fn within(self, label: &str) -> Self {
        let named = |why| format!("submodule {label}: {why}");
        match self {
            Self::Found(why) => Self::Found(named(why)),
            Self::Unread(why) => Self::Unread(named(why)),
        }
    }
}

impl From<TreeError> for Unclean {
    fn from(e: TreeError) -> Self {
        Self::Unread(e.to_string())
    }
}

impl From<Unclean> for TreeError {
    fn from(e: Unclean) -> Self {
        Self::BranchBlocked(e.why())
    }
}

pub(crate) fn in_progress(state: &str) -> String {
    format!("an operation is in progress ({state})")
}

impl Trees {
    /// Remove the tree `listed` (its `task.json` when the trees were listed) when nothing in
    /// it can be lost (the module's rules), else keep it and say why. `locked` is the
    /// directory whose turn lock the caller holds: the tree's own path, or the tree is kept.
    /// [`Clean::Removed`] leaves the record and any legacy `turn.lock` for [`Trees::finish_removal`].
    pub fn remove_if_clean(&self, locked: &Path, listed: &TaskFile) -> Result<Clean> {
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
        if !is_file(&dir.join(TASK_FILE)) {
            return kept("no readable task.json");
        }
        let Ok(f) = read_task(&dir) else {
            return kept("no readable task.json");
        };
        if !same_tree(&f, listed) {
            return kept("task.json is not the listed tree's");
        }
        if let Err(why) = only_bridge_entries(&dir, &BRIDGE_ENTRIES) {
            return kept(why);
        }
        let src = dir.join("src");
        if !is_dir(&src) {
            return kept("no checkout");
        }
        // 2. Its HEAD, and nothing in progress.
        let head = match self.head_and_state(&src) {
            Ok(h) => h,
            Err(e) => return kept(e.why()),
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
        let Some(clone) = self.existing_clone(&task.repo) else {
            return kept("no clone");
        };
        let _guard = self.lock_clone(&task.repo)?;
        // A clean-removal record beside `task.json` is one that stopped before it took
        // effect: the tree is live, the record stale.
        if std::fs::symlink_metadata(dir.join(CLEANING_FILE)).is_ok() {
            remove_regular(&dir.join(CLEANING_FILE))?;
        }
        // The caller knows the task ended. Git proves the work was pushed.
        if !review {
            let (_, tips) = self.pushed_heads(&src, &task.repo, "")?;
            if self
                .prove_pushed(&src, &head, &tips, "unpushed HEAD")
                .is_err()
            {
                return kept("unpushed HEAD");
            }
        }
        // 4. The checkout last.
        if let Err(e) = self.checkout_is_clean(&src, &head) {
            return kept(e.why());
        }
        // Measured while the checkout and its build output are there.
        let freed_bytes = crate::dir_size(&dir);
        // 5. The record leaves `task.json` for the clean-removal record: from here the
        // directory is no tree to reuse, and only this module resumes it.
        let c = Cleaning {
            task: f.clone(),
            head: head.clone(),
        };
        write_fresh(&dir, CLEANING_FILE, &c)?;
        let task_file = dir.join(TASK_FILE);
        std::fs::remove_file(&task_file).map_err(|e| TreeError::io(&task_file, e))?;
        // The last gate: git's own refusal of anything it would lose. It keeps every
        // checkout with submodules, and nothing here forces it (PROTO-25).
        let out = self
            .git
            .output(&clone, ["worktree", "remove", &src.to_string_lossy()]);
        let refused = match &out {
            Ok(o) if o.ok => None,
            Ok(o) => Some(first_line(&o.stderr)),
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = refused {
            // A tree again, as it was: `task.json` first, so a stop between the two leaves
            // a live tree with a stale record.
            write_fresh(&dir, TASK_FILE, &f)?;
            remove_regular(&dir.join(CLEANING_FILE))?;
            return kept(format!("git worktree remove refused: {why}"));
        }
        self.checkout_gone(&clone, &dir, &c, freed_bytes)
    }

    /// Resume a clean removal that stopped (hgl-ai#538): the directory `locked` (its turn
    /// lock held by the caller) holds the clean-removal record and no `task.json`. The record
    /// must be read as a regular file and name this directory. A checkout still there is a
    /// tree again (`task.json` back from the record) and judged from the start by
    /// [`Trees::remove_if_clean`]; with the checkout gone the rest goes as a removal's would,
    /// any entry not the bridge's keeping it.
    pub fn resume_clean(&self, locked: &Path) -> Result<Clean> {
        let Some((dir, c)) = self.cleaning_at(locked) else {
            return kept("a stopped removal's record cannot be read, or names another tree");
        };
        {
            let _guard = self.lock_clone(&c.task.repo)?;
            if let Some(gone) = self.resume_locked(&dir, &c)? {
                return Ok(gone);
            }
        }
        let Ok(f) = read_task(&dir) else {
            return kept("no readable task.json");
        };
        self.remove_if_clean(locked, &f)
    }

    /// Finish the clean removal of the tree `removed` (the record [`Clean::Removed`] gave)
    /// in the directory `locked` once it is deregistered: under the clone's lock, only while
    /// the directory still holds that record, no `task.json` and no checkout, and nothing
    /// but the record and any legacy `turn.lock`. `Some` is why it is kept.
    pub fn finish_removal(&self, locked: &Path, removed: &TaskFile) -> Result<Option<String>> {
        let Some((dir, c)) = self.cleaning_at(locked) else {
            return Ok(Some("its record changed".into()));
        };
        if !same_tree(&c.task, removed) {
            return Ok(Some("its record changed".into()));
        }
        let _guard = self.lock_clone(&c.task.repo)?;
        self.finish_locked(&dir, removed)
    }

    /// For a create, under the clone's lock: a clean removal stopped in `dir` is resumed
    /// first, through the same gates. With the checkout there the tree is live again (and
    /// reused); with it gone the removal finishes and the tree is made anew. Anything else is
    /// an error, and nothing is removed.
    pub(crate) fn resume_for_create(&self, dir: &Path) -> Result<()> {
        if absent(&dir.join(CLEANING_FILE)) {
            return Ok(());
        }
        let refuse = |why: &str| {
            Err(TreeError::Invalid(format!(
                "{}: a stopped clean removal {why}; the directory is kept",
                dir.display()
            )))
        };
        let Some((dir, c)) = self.cleaning_at(dir) else {
            return refuse("whose record cannot be read, or names another tree");
        };
        match self.resume_locked(&dir, &c)? {
            None => Ok(()),
            Some(Clean::Kept(why)) => refuse(&why),
            Some(Clean::Removed(..)) => match self.finish_locked(&dir, &c.task)? {
                None => Ok(()),
                Some(why) => refuse(&why),
            },
        }
    }

    /// Before anything replaces or removes the task directory `dir` (hgl-ai#538, review
    /// 6124934184), under the clone's lock: a stopped clean removal there is resumed first
    /// ([`Trees::resume_for_create`]), and a `task.json` there must be a regular, readable
    /// record of this tree. Anything else is an error, and nothing is touched.
    pub(crate) fn check_before_replace(
        &self,
        dir: &Path,
        seat: &crate::Seat,
        task: &crate::TaskKey,
        review: bool,
    ) -> Result<()> {
        if absent(dir) {
            return Ok(());
        }
        self.resume_for_create(dir)?;
        let task_file = dir.join(TASK_FILE);
        if absent(&task_file) {
            return Ok(());
        }
        let ours = read_task(dir)
            .is_ok_and(|f| (f.seat.as_str(), &f.task(), f.review) == (seat.as_str(), task, review));
        if !ours {
            return Err(TreeError::Invalid(format!(
                "{}: task.json is not a readable record of this tree; the directory is kept",
                dir.display()
            )));
        }
        Ok(())
    }

    /// The clean-removal record in the directory `locked`, read as a regular file, when it
    /// names that directory (its own path, by the layout) and a full commit id.
    fn cleaning_at(&self, locked: &Path) -> Option<(std::path::PathBuf, Cleaning)> {
        let dir = std::fs::canonicalize(locked).ok()?;
        let c: Cleaning =
            serde_json::from_str(&read_regular(&dir.join(CLEANING_FILE)).ok()?).ok()?;
        check_head(&c.head).ok()?;
        let own = self
            .layout
            .task_dir(&c.task.seat, &c.task.task(), c.task.review)
            .ok()?;
        let own = self.layout.confine_existing(&own).ok()?;
        (own == dir).then_some((dir, c))
    }

    /// Under the clone's lock, a stopped clean removal of record `c` in `dir`: `None` when
    /// the directory is a live tree (again), else what finishing the removed checkout did.
    fn resume_locked(&self, dir: &Path, c: &Cleaning) -> Result<Option<Clean>> {
        let record = dir.join(CLEANING_FILE);
        let keep = |why: &str| Ok(Some(Clean::Kept(why.to_string())));
        let task_file = dir.join(TASK_FILE);
        if !absent(&task_file) {
            // Stopped before it took effect: the tree is live, but only with a readable
            // record of its own; anything else at `task.json` keeps it all.
            let live = read_regular(&task_file)
                .ok()
                .and_then(|t| serde_json::from_str::<TaskFile>(&t).ok())
                .is_some_and(|f| {
                    (f.seat.as_str(), f.task(), f.review)
                        == (c.task.seat.as_str(), c.task.task(), c.task.review)
                });
            if !live {
                return keep("task.json is not a readable record of this tree");
            }
            remove_regular(&record)?;
            return Ok(None);
        }
        let src = dir.join("src");
        if !absent(&src) {
            // Stopped before the checkout went: a tree again, judged anew. Only with every
            // entry the bridge's, and `task.json` written fresh, nothing opened by name.
            if !is_dir(&src) {
                return keep("src is not a directory");
            }
            if let Err(why) = only_bridge_entries(dir, &BRIDGE_ENTRIES) {
                return keep(&why);
            }
            write_fresh(dir, TASK_FILE, &c.task)?;
            remove_regular(&record)?;
            return Ok(None);
        }
        let Some(clone) = self.existing_clone(&c.task.repo) else {
            return Ok(Some(Clean::Kept("no clone".into())));
        };
        let freed = crate::dir_size(dir);
        self.checkout_gone(&clone, dir, c, freed).map(Some)
    }

    /// After the checkout went (git accepted it): every entry still the bridge's (else the
    /// directory is kept, whole), the branch only by one compare-and-delete at the verified
    /// `HEAD` unless another live tree names it, then the entries but the record and any
    /// legacy `turn.lock`.
    fn checkout_gone(&self, clone: &Path, dir: &Path, c: &Cleaning, freed: u64) -> Result<Clean> {
        if !absent(&dir.join("src")) {
            return kept("the checkout is still there");
        }
        if let Err(why) = only_bridge_entries(dir, &BRIDGE_ENTRIES) {
            return kept(why);
        }
        let f = &c.task;
        let mut local_branch = None;
        if let Some(b) = f.local().filter(|_| !f.review)
            && self.live_tree_of(clone, &f.repo, b, Some(dir))?.is_none()
        {
            let out = self.git.output(
                clone,
                ["update-ref", "-d", &format!("refs/heads/{b}"), &c.head],
            )?;
            if out.ok {
                local_branch = Some(b.to_string());
            }
        }
        for (name, is_dir) in BRIDGE_ENTRIES
            .iter()
            .filter(|(n, _)| !["src", TASK_FILE, "turn.lock", CLEANING_FILE].contains(n))
        {
            let p = dir.join(name);
            match std::fs::symlink_metadata(&p) {
                Ok(m) if *is_dir && m.is_dir() => self.remove_dir(&p),
                Ok(m) if !*is_dir && m.is_file() => {
                    std::fs::remove_file(&p).map_err(|e| TreeError::io(&p, e))
                }
                Ok(_) => return kept(format!("{name} beside src is not the bridge's")),
                Err(_) => continue,
            }?;
        }
        let key = crate::tree_key(&self.host, &f.seat, &f.task(), f.review);
        Ok(Clean::Removed(
            Removed {
                key,
                dir: dir.to_path_buf(),
                branch: f.branch.clone(),
                local_branch,
                freed_bytes: freed,
                salvage: None,
            },
            f.clone(),
        ))
    }

    /// The last step, under the clone's lock and the turn lock (the caller's): only while
    /// the directory holds nothing but the record and any legacy `turn.lock`, it leaves the task's
    /// path by one rename to a hidden sibling, so a stop leaves either the whole directory,
    /// recognized, or nothing at the path; nothing at the task's path is ever deleted. Then
    /// the retired directory's own files and the directory go; anything else found there
    /// stays, with it. `Some` is why it is kept.
    fn finish_locked(&self, dir: &Path, removed: &TaskFile) -> Result<Option<String>> {
        if !absent(&dir.join(TASK_FILE)) || !absent(&dir.join("src")) {
            return Ok(Some("the directory is a tree again".into()));
        }
        let still = read_regular(&dir.join(CLEANING_FILE))
            .ok()
            .and_then(|t| serde_json::from_str::<Cleaning>(&t).ok())
            .is_some_and(|c| same_tree(&c.task, removed));
        if !still {
            return Ok(Some("its record changed".into()));
        }
        if let Err(why) = only_bridge_entries(dir, &LAST_ENTRIES) {
            return Ok(Some(why));
        }
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Ok(Some("the directory has no parent".into()));
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let retired = parent.join(format!(
            "{RETIRED}{}.{}.{nanos}",
            name.to_string_lossy(),
            std::process::id()
        ));
        std::fs::rename(dir, &retired).map_err(|e| TreeError::io(dir, e))?;
        if only_bridge_entries(&retired, &LAST_ENTRIES).is_ok() {
            for (name, _) in LAST_ENTRIES {
                let p = retired.join(name);
                if !absent(&p) {
                    remove_regular(&p)?;
                }
            }
            std::fs::remove_dir(&retired).map_err(|e| TreeError::io(&retired, e))?;
        } else {
            tracing::warn!(dir = %retired.display(), "a retired task directory holds more than its record; kept");
        }
        if let Some(clone) = self.existing_clone(&removed.repo) {
            let _ = self.git.output(&clone, ["worktree", "prune"]);
        }
        Ok(None)
    }

    fn existing_clone(&self, repo: &str) -> Option<std::path::PathBuf> {
        self.layout
            .clone_dir(repo)
            .ok()
            .filter(|c| c.join("HEAD").is_file())
    }

    /// The operation in progress in the checkout, by its name in [`IN_PROGRESS`].
    pub(super) fn operation(&self, src: &Path) -> Judged<Option<&'static str>> {
        let git_dir = self.pinned(src, &["rev-parse", "--absolute-git-dir"])?;
        let git_dir = Path::new(git_dir.strip_suffix('\n').unwrap_or(&git_dir));
        for state in IN_PROGRESS {
            let there = git_dir.join(state).try_exists();
            if there.map_err(|_| Unclean::Unread(format!("{state} cannot be read")))? {
                return Ok(Some(state));
            }
        }
        Ok(None)
    }

    /// The checkout's `HEAD`, and that no operation is in progress. `Err` is why not.
    pub(super) fn head_and_state(&self, src: &Path) -> Judged<String> {
        if let Some(state) = self.operation(src)? {
            return Err(Unclean::Found(in_progress(state)));
        }
        let head = self.pinned(src, &["rev-parse", "HEAD"])?.trim().to_string();
        check_head(&head).map_err(|_| Unclean::Unread("HEAD cannot be read".into()))?;
        Ok(head)
    }

    fn pinned(&self, src: &Path, args: &[&str]) -> Judged<String> {
        let mut all: Vec<&str> = PINNED.to_vec();
        all.extend_from_slice(args);
        let why = || format!("git {} cannot be read", args.join(" "));
        let out = self
            .git
            .output(src, all)
            .ok()
            // A warning (a directory it could not read, say) is an incomplete answer.
            .filter(|o| o.ok && o.stderr.trim().is_empty())
            .ok_or_else(|| Unclean::Unread(why()))?;
        // Bytes that were not UTF-8 were decoded lossily: its paths are not the ones on
        // disk. That is no failure, and asking again changes nothing.
        if out.stdout.contains(char::REPLACEMENT_CHARACTER) {
            return Err(Unclean::Found(why()));
        }
        Ok(out.stdout)
    }

    /// Rule 4: the checkout read with pinned flags, at `head`. `Err` is why it is not clean.
    pub(super) fn checkout_is_clean(&self, src: &Path, head: &str) -> Judged<()> {
        self.check_changes(src, head, false).map(|_| ())
    }

    /// The tracked paths that Git was told not to look at.
    fn marked(&self, src: &Path) -> Judged<Vec<String>> {
        let listed = self.pinned(src, &["ls-files", "-v", "-z"])?;
        Ok(listed
            .split_terminator('\0')
            // `S`: skip-worktree; a lower-case tag: assume-unchanged.
            .filter(|entry| entry.starts_with(|tag: char| tag == 'S' || tag.is_ascii_lowercase()))
            .filter_map(|entry| entry.get(2..))
            .map(str::to_owned)
            .collect())
    }

    /// A sample of the paths that keep the checkout from being clean, for display, and the
    /// number omitted.
    pub(super) fn edits(&self, src: &Path) -> Judged<(Vec<String>, usize)> {
        let mut paths = self.marked(src)?;
        let marked: std::collections::HashSet<_> = paths.iter().cloned().collect();
        let args = [
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ];
        let status = self.pinned(src, &args)?;
        let modules = self.has_modules(src)?;
        for entry in status.split_terminator('\0') {
            let (Some(state), Some(path)) = (entry.get(..2), entry.get(3..)) else {
                continue;
            };
            let clean = if state == "!!" {
                is_build_output(src, path)
            } else {
                // A staged pin is an edit, wherever the submodule itself stands.
                modules
                    && (state == "??" || state.starts_with(' '))
                    && self.left_alone(src, path.trim_end_matches('/'))?
            };
            if !clean && !marked.contains(path) {
                paths.push(path.to_owned());
            }
        }
        let omitted = paths.len().saturating_sub(crate::MAX_FILES);
        paths.truncate(crate::MAX_FILES);
        let files = paths.iter().map(|path| crate::refresh_label(path));
        Ok((files.collect(), omitted))
    }

    /// For override salvage, permit only changes the patch can capture. Keep
    /// checking later paths even after the first patchable edit.
    pub(super) fn check_changes(&self, src: &Path, head: &str, salvage: bool) -> Judged<bool> {
        let found = |why: String| Err(Unclean::Found(why));
        let mut edits = false;
        if !self.marked(src)?.is_empty() {
            return found("an index entry is marked skip-worktree or assume-unchanged".into());
        }
        let status = self.pinned(
            src,
            &[
                "status",
                "--porcelain=v2",
                "-z",
                // A rename would have its old path in an entry of its own.
                "--no-renames",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=none",
            ],
        )?;
        for entry in status.split_terminator('\0') {
            match entry.split_once(' ') {
                Some(("!", path)) if is_build_output(src, path) => {}
                Some(("!", path)) => return found(format!("ignored {path} is not build output")),
                Some(("?", path)) if salvage && !path.ends_with('/') => edits = true,
                Some(("?", path)) => {
                    // Of a submodule that the present commit no longer has.
                    let clean = match path.strip_suffix('/') {
                        Some(path) => self.left_alone(src, path)?,
                        None => false,
                    };
                    if !clean {
                        return found(format!("untracked {path}"));
                    }
                }
                // An unstaged change of a submodule: judged below.
                Some(("1", fields))
                    if fields.starts_with('.')
                        && fields.split(' ').nth(1).is_some_and(|s| s.starts_with('S')) => {}
                Some(("1", fields))
                    if salvage && fields.split_whitespace().nth(1) == Some("N...") =>
                {
                    edits = true
                }
                // A header, which `status.showStash` adds.
                Some(("#", _)) => {}
                _ => return found("uncommitted changes".into()),
            }
        }
        self.submodules_clean(src)?;
        // Unchanged since it was read before checking the files.
        let now = self.head_and_state(src)?;
        if !now.eq_ignore_ascii_case(head) {
            return Err(Unclean::Unread("HEAD moved".into()));
        }
        Ok(edits)
    }
}

/// Keep interrupted writes and salvage indexes inside a known bridge directory.
pub(super) fn scratch_dir(dir: &Path) -> Result<std::path::PathBuf> {
    let tmp = dir.join("tmp");
    if absent(&tmp) {
        std::fs::create_dir(&tmp).map_err(|e| TreeError::io(&tmp, e))?;
    } else if !is_dir(&tmp) {
        return Err(TreeError::Invalid(format!(
            "{} is not the bridge's directory",
            tmp.display()
        )));
    }
    Ok(tmp)
}

/// Write `value` as JSON to `dir/name`, atomically, through a temporary file made fresh in
/// the bridge's `tmp/` (created exclusively: never an existing name opened, nothing of
/// anyone's truncated) and renamed into place.
pub(super) fn write_fresh<T: serde::Serialize>(dir: &Path, name: &str, value: &T) -> Result<()> {
    use std::io::Write;
    let p = dir.join(name);
    let text = serde_json::to_string_pretty(value).map_err(|source| TreeError::Json {
        path: p.clone(),
        source,
    })?;
    let tmp = scratch_dir(dir)?;
    let mut fresh = tempfile::NamedTempFile::new_in(&tmp).map_err(|e| TreeError::io(&tmp, e))?;
    writeln!(fresh, "{text}")
        .and_then(|()| fresh.as_file().sync_all())
        .map_err(|e| TreeError::io(fresh.path(), e))?;
    fresh.persist(&p).map_err(|e| TreeError::io(&p, e.error))?;
    Ok(())
}

/// Whether every entry of `dir` is one of `allowed`, of its type. `Err` is why not.
pub(crate) fn only_bridge_entries(
    dir: &Path,
    allowed: &[(&str, bool)],
) -> std::result::Result<(), String> {
    let entries =
        std::fs::read_dir(dir).map_err(|_| "the task directory cannot be read".to_string())?;
    for e in entries {
        let e = e.map_err(|_| "the task directory cannot be read".to_string())?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Some((_, want_dir)) = allowed.iter().find(|(n, _)| *n == name) else {
            return Err(format!("{name} beside src"));
        };
        let ok = std::fs::symlink_metadata(e.path())
            .is_ok_and(|m| if *want_dir { m.is_dir() } else { m.is_file() });
        if !ok {
            return Err(format!("{name} beside src is not the bridge's"));
        }
        if name == "undo" {
            check_undo_archives(dir, &e.path())?;
        }
    }
    Ok(())
}

/// The operator allows journaled originals to go with the tree. An interrupted undo can
/// also hold the only copy of an edit under a different name, so keep the tree in that case.
fn check_undo_archives(dir: &Path, undo: &Path) -> std::result::Result<(), String> {
    let unread = || "undo beside src cannot be read".to_string();
    let mut entries = std::fs::read_dir(undo).map_err(|_| unread())?.peekable();
    if entries.peek().is_none() {
        return Ok(());
    }
    let journal = crate::open_regular(&dir.join("work.json"))
        .ok()
        .and_then(|file| serde_json::from_reader::<_, serde_json::Value>(file).ok())
        .ok_or_else(|| "undo beside src has no readable work journal".to_string())?;
    let archives = journal
        .get("archived")
        .and_then(serde_json::Value::as_object);
    for entry in entries {
        let entry = entry.map_err(|_| unread())?;
        let name = entry.file_name();
        let tracked = name.to_str().is_some_and(|name| {
            name.starts_with("orig.")
                && archives.is_some_and(|archives| archives.contains_key(name))
        });
        if !tracked || !entry.file_type().map_err(|_| unread())?.is_file() {
            return Err(format!(
                "untracked entry in undo beside src: {}",
                name.to_string_lossy()
            ));
        }
    }
    Ok(())
}

/// Remove `p` when it is a regular file; anything else is an error and stays.
fn remove_regular(p: &Path) -> Result<()> {
    if !is_file(p) {
        return Err(TreeError::Invalid(format!(
            "{} is not a regular file",
            p.display()
        )));
    }
    std::fs::remove_file(p).map_err(|e| TreeError::io(p, e))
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
            "py/other/a.py",
            "py/other/__pycache__/a.cpython-312.pyc",
            "py/other/__pycache__/absent.cpython-312.pyc",
            "py/dot/widget.py",
            "py/dot/__pycache__/widget.preview.cpython-312.pyc",
            "py/dot2/widget.preview.py",
            "py/dot2/__pycache__/widget.preview.cpython-312.opt-1.pyc",
            "notes/__pycache__/x.cpython-312.pyc",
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
            "py/other/__pycache__/a.cpython-312.pyc",
            "py/dot2/__pycache__/widget.preview.cpython-312.opt-1.pyc",
            "py/dot2/__pycache__/",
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
            // Bytecode without its own source, alone or in a cache (r6 on 8cd2481b).
            "py/other/__pycache__/absent.cpython-312.pyc",
            "py/other/__pycache__/",
            // A dotted module is matched whole, not by its first part (r6 on 4f2c2a31).
            "py/dot/__pycache__/widget.preview.cpython-312.pyc",
            "py/dot/__pycache__/",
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
