//! The reclaim pass of task trees' build output (hgl-ai#538, docs/protocol.md PROTO-27), in
//! the bridge's daily report. Rules 7-10 of the architect's note on #538:
//!
//! - Candidate: a task directory whose `task.json` reads and names that directory (its seat,
//!   task and kind), idle by its turn lock (not held) and its turns' traces (logs, prompts,
//!   `build-logs`: none for [`QUIET`]), never by its build output's times. It is judged and
//!   removed under the turn lock, taken first. A directory without one is never selected:
//!   it is listed as `unowned`.
//! - Deletable: only the tree's [`BUILD_DIR`], the turn's `CARGO_TARGET_DIR` and where
//!   `hgl-ai build run` writes its outputs (`build/target`, `build/intermediates`): a real
//!   directory (no symlink), its canonical path inside the task directory and outside its
//!   checkout. Never `src`, never a path git tracks or salvage would save.
//! - Dry run: the same selection and lock as `on`; it removes nothing. One
//!   `would remove <task> <path> <bytes> <reason>` line per path, one `skip <path> <reason>`
//!   per refusal, then the totals. Paths are relative to `work_root`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hgl_ai_config::Reclaim;
use hgl_ai_tree::{Layout, TaskFile};

use hgl_ai_bridge::lock::TURN_LOCK;

/// A task tree's build output: the turn's `CARGO_TARGET_DIR` (crates/roles/src/turn.rs) and
/// `hgl-ai build run`'s `$HGL_AI_BUILD_DIR`.
pub const BUILD_DIR: &str = "build";
/// What a turn or a build in a task tree leaves each time, an up-to-date (`Fresh`) cargo
/// build included.
const TRACES: [&str; 3] = ["log", "prompts", "build-logs"];
/// Build output of a tree used this recently is kept.
pub const QUIET: Duration = Duration::from_secs(86_400);

/// One line of the pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    /// Removed (`on`) or would be (`dry-run`).
    Remove {
        task: String,
        path: String,
        bytes: u64,
        reason: String,
    },
    Skip {
        path: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub dry_run: bool,
    pub lines: Vec<Line>,
}

impl Report {
    /// The paths removed, or that a dry run would remove.
    pub fn removed(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter_map(|l| match l {
                Line::Remove { path, .. } => Some(path.as_str()),
                Line::Skip { .. } => None,
            })
            .collect()
    }

    pub fn render(&self) -> String {
        let verb = if self.dry_run {
            "would remove"
        } else {
            "removed"
        };
        let (mut n, mut bytes, mut skipped) = (0, 0, 0);
        let mut out = String::new();
        for l in &self.lines {
            match l {
                Line::Remove {
                    task,
                    path,
                    bytes: b,
                    reason,
                } => {
                    n += 1;
                    bytes += b;
                    out.push_str(&format!("{verb} {task} {path} {b} {reason}\n"));
                }
                Line::Skip { path, reason } => {
                    skipped += 1;
                    out.push_str(&format!("skip {path} {reason}\n"));
                }
            }
        }
        out.push_str(&format!(
            "totals: {verb} {n} directories, {bytes} bytes; {skipped} skipped\n"
        ));
        out
    }
}

/// The tree's last turn or build: the newest of its [`TRACES`], their entries, and
/// `task.json`. Not the turn lock: taking it writes it, the pass's own take included.
/// `Err` when a trace that is there cannot be read (review 6123977261): its evidence is
/// unknown, so the tree is not judged idle. A trace directory that does not exist is none.
pub fn last_use(task: &Path) -> Result<Option<SystemTime>, &'static str> {
    const UNREAD: &str = "its turn traces cannot be read";
    let stamp = |p: &Path| -> Result<Option<SystemTime>, &'static str> {
        match std::fs::symlink_metadata(p) {
            Ok(m) => m.modified().map(Some).map_err(|_| UNREAD),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(UNREAD),
        }
    };
    let mut newest = stamp(&task.join("task.json"))?;
    for t in TRACES {
        let d = task.join(t);
        newest = newest.max(stamp(&d)?);
        match std::fs::read_dir(&d) {
            Ok(rd) => {
                for e in rd {
                    let e = e.map_err(|_| UNREAD)?;
                    newest = newest.max(stamp(&e.path())?);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(UNREAD),
        }
    }
    Ok(newest)
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

fn days(d: Duration) -> String {
    format!("{}d", d.as_secs() / 86_400)
}

/// The pass over the task directories `trees` (each with its `task.json`, when it reads)
/// under `layout`: build output over `budget` bytes in idle trees is listed (`dry-run`) or
/// removed (`on`); `off` does nothing. Blocking: run it off the runtime.
pub fn reclaim(
    layout: &Layout,
    trees: &[(PathBuf, Option<TaskFile>)],
    budget: u64,
    mode: Reclaim,
    now: SystemTime,
) -> Report {
    reclaim_with(layout, trees, budget, mode, now, |_| {})
}

/// [`reclaim`], with `before_lock` run on each candidate just before its turn lock is taken
/// (a test's turn runs there).
/// `p` is a directory and not a symlink.
fn real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// `p` is a regular file and not a symlink.
fn real_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

/// A task directory's turn lock, taken by the pass (review 6123735075): opened as it is,
/// never created, never followed through a symlink, never truncated or written. Unlocked
/// on drop.
struct TurnLock(std::fs::File);

impl Drop for TurnLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: flock(2) on our own open descriptor.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

enum Lock {
    Taken(TurnLock),
    /// A turn holds it.
    Held,
    /// No lock to take as it is: the reason.
    Refused(&'static str),
}

/// Take `dir`'s turn lock without creating or following anything, and check it is still
/// the file at its path.
fn take_turn_lock(dir: &Path) -> Lock {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = dir.join(TURN_LOCK);
    let f = match std::fs::OpenOptions::new()
        .read(true)
        // Non-blocking: a FIFO planted as `turn.lock` returns at once, and is refused as no
        // regular file (review 6124043474).
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Lock::Refused("no turn lock"),
        Err(_) => return Lock::Refused("its turn lock is a symlink or unreadable"),
    };
    let Ok(held) = f.metadata() else {
        return Lock::Refused("its turn lock is unreadable");
    };
    if !held.is_file() {
        return Lock::Refused("its turn lock is not a file");
    }
    // SAFETY: flock(2) on our own open descriptor.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK) {
            Lock::Held
        } else {
            Lock::Refused("its turn lock cannot be taken")
        };
    }
    let lock = TurnLock(f);
    // The file locked is the one at the path now: not swapped since it was opened.
    match std::fs::symlink_metadata(&path) {
        Ok(now) if now.is_file() && (now.dev(), now.ino()) == (held.dev(), held.ino()) => {
            Lock::Taken(lock)
        }
        _ => Lock::Refused("its turn lock was replaced"),
    }
}

/// Why the task directory `dir` is not one the pass may act on, as it is now: its seat
/// directory and itself real directories two levels below `root` (canonical path too),
/// its `task.json` a regular file naming it. `Ok` gives the task file.
fn owned(layout: &Layout, root_c: &Path, dir: &Path) -> Result<TaskFile, &'static str> {
    let root = layout.root();
    let Some(seat) = dir.parent().filter(|s| s.parent() == Some(root)) else {
        return Err("not a task directory under work_root");
    };
    if !real_dir(seat) || !real_dir(dir) {
        return Err("a symlink or not a directory");
    }
    let (Some(s), Some(t)) = (seat.file_name(), dir.file_name()) else {
        return Err("not a task directory under work_root");
    };
    if dir.canonicalize().ok() != Some(root_c.join(s).join(t)) {
        return Err("not confined to work_root");
    }
    if !real_file(&dir.join("task.json")) {
        return Err("unowned: no readable task.json");
    }
    let Ok(f) = hgl_ai_tree::read_task(dir) else {
        return Err("unowned: no readable task.json");
    };
    if !layout
        .task_dir(&f.seat, &f.task(), f.review)
        .is_ok_and(|d| d == *dir)
    {
        return Err("unowned: task.json names another directory");
    }
    Ok(f)
}

fn reclaim_with(
    layout: &Layout,
    trees: &[(PathBuf, Option<TaskFile>)],
    budget: u64,
    mode: Reclaim,
    now: SystemTime,
    mut before_lock: impl FnMut(&Path),
) -> Report {
    let root = layout.root();
    let mut report = Report {
        dry_run: mode != Reclaim::On,
        lines: Vec::new(),
    };
    if mode == Reclaim::Off {
        return report;
    }
    let skip = |path: &Path, reason: &str| Line::Skip {
        path: rel(root, path),
        reason: reason.to_string(),
    };
    let Ok(root_c) = root.canonicalize() else {
        return report;
    };
    for (dir, _) in trees {
        // Rules 7 and 8, as the directory is before the lock: nothing is taken or opened
        // for one that does not qualify.
        if let Err(why) = owned(layout, &root_c, dir) {
            report.lines.push(skip(dir, why));
            continue;
        }
        let build = dir.join(BUILD_DIR);
        if std::fs::symlink_metadata(&build).is_err() {
            continue;
        }
        before_lock(dir);
        // Rule 7: the turn lock first, as it is (review 6123735075).
        let _lock = match take_turn_lock(dir) {
            Lock::Taken(l) => l,
            Lock::Held => {
                report.lines.push(skip(&build, "in use by a turn"));
                continue;
            }
            Lock::Refused(why) => {
                report.lines.push(skip(dir, why));
                continue;
            }
        };
        // Everything again under the lock: anything changed or uncertain is no action.
        let f = match owned(layout, &root_c, dir) {
            Ok(f) => f,
            Err(why) => {
                report.lines.push(skip(dir, why));
                continue;
            }
        };
        if !real_dir(&build) {
            report
                .lines
                .push(skip(&build, "a symlink or not a directory"));
            continue;
        }
        let dir_c = root_c.join(dir.strip_prefix(root).unwrap_or(dir));
        if build.canonicalize().ok() != Some(dir_c.join(BUILD_DIR)) {
            report
                .lines
                .push(skip(&build, "not confined to its task directory"));
            continue;
        }
        let bytes = hgl_ai_tree::dir_size(&build);
        if bytes <= budget {
            continue;
        }
        let idle = match last_use(dir) {
            Ok(used) => used
                .and_then(|t| now.duration_since(t).ok())
                .unwrap_or(Duration::ZERO),
            Err(why) => {
                report.lines.push(skip(dir, why));
                continue;
            }
        };
        if idle < QUIET {
            report
                .lines
                .push(skip(&build, "a turn or build within a day"));
            continue;
        }
        let reason = format!("idle {}, over the budget", days(idle));
        if mode == Reclaim::On
            && let Err(e) = std::fs::remove_dir_all(&build)
        {
            tracing::warn!(dir = %build.display(), "removing build output: {e}");
            report
                .lines
                .push(skip(&build, &format!("removal failed: {}", e.kind())));
            continue;
        }
        report.lines.push(Line::Remove {
            task: format!(
                "{}#{}{}",
                f.repo,
                f.issue,
                if f.review { " review" } else { "" }
            ),
            path: rel(root, &build),
            bytes,
            reason,
        });
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_bridge::lock::FileLock;

    const OLD: Duration = Duration::from_secs(3 * 86_400 + 3600);

    /// The observed time every judgment and fixture age hangs off, so the tests make no
    /// wall-clock reads (hgl-ai#305): a fixed instant past the Unix epoch.
    fn observed() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn set_age(p: &Path, age: Duration) {
        let t = observed() - age;
        let f = if p.is_dir() {
            std::fs::File::open(p)
        } else {
            std::fs::File::options().write(true).open(p)
        };
        f.unwrap().set_modified(t).unwrap();
    }

    /// Every entry under `p`, and `p`, last modified `age` ago.
    fn age_all(p: &Path, age: Duration) {
        let mut stack = vec![p.to_path_buf()];
        let mut all = Vec::new();
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                if e.path().is_dir() && !e.path().is_symlink() {
                    stack.push(e.path());
                }
                all.push(e.path());
            }
        }
        for e in all.iter().rev().filter(|e| !e.is_symlink()) {
            set_age(e, age);
        }
        set_age(p, age);
    }

    fn task_file(seat: &str, issue: u64) -> TaskFile {
        serde_json::from_value(serde_json::json!({
            "seat": seat, "repo": "demo", "issue": issue, "base": "origin/main",
            "start": "0000000000000000000000000000000000000000", "created_at": "20261120T000000Z",
        }))
        .unwrap()
    }

    /// A task tree with build output (cargo's and both recipe outputs) and a checkout with a
    /// local edit, all last used `age` ago.
    fn tree(layout: &Layout, seat: &str, issue: u64, age: Duration) -> (PathBuf, Option<TaskFile>) {
        let f = task_file(seat, issue);
        let dir = layout.task_dir(&f.seat, &f.task(), false).unwrap();
        for d in [
            "build/debug",
            "build/target/debug",
            "build/intermediates",
            "log",
            "src",
        ] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("build/debug/blob"), vec![0u8; 2000]).unwrap();
        std::fs::write(dir.join("build/target/debug/out"), vec![0u8; 2000]).unwrap();
        std::fs::write(dir.join("build/intermediates/o"), vec![0u8; 2000]).unwrap();
        std::fs::write(dir.join("log/turn-1.out"), "x").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "fn edited() {}").unwrap();
        std::fs::write(dir.join("task.json"), serde_json::to_vec(&f).unwrap()).unwrap();
        // A turn made it: its lock is there.
        std::fs::write(dir.join(TURN_LOCK), "").unwrap();
        age_all(&dir, age);
        (dir, Some(f))
    }

    fn layout(d: &tempfile::TempDir) -> Layout {
        Layout::new(d.path().display().to_string()).unwrap()
    }

    /// Rule 10: the dry run selects exactly what `on` removes, on one fixture; `on` removes
    /// only those build directories, never a checkout or an unowned directory.
    #[test]
    fn the_dry_run_selects_what_on_removes() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let now = observed();
        let mut trees = vec![
            tree(&l, "w1", 1, OLD),
            tree(&l, "w1", 2, OLD),
            tree(&l, "w2", 3, Duration::ZERO),
        ];
        // Under the budget.
        let (small, f) = tree(&l, "w2", 4, OLD);
        std::fs::remove_dir_all(small.join("build/target")).unwrap();
        std::fs::remove_dir_all(small.join("build/intermediates")).unwrap();
        trees.push((small.clone(), f));
        // Unowned: no task.json, its build output and a tagged src.
        let (orphan, _) = tree(&l, "w3", 5, OLD);
        std::fs::remove_file(orphan.join("task.json")).unwrap();
        trees.push((orphan.clone(), None));
        // A task.json naming another directory.
        let (moved, _) = tree(&l, "w3", 6, OLD);
        std::fs::write(
            moved.join("task.json"),
            serde_json::to_vec(&task_file("w3", 7)).unwrap(),
        )
        .unwrap();
        set_age(&moved.join("task.json"), OLD);
        trees.push((moved.clone(), None));
        let dry = reclaim(&l, &trees, 3000, Reclaim::DryRun, now);
        let text = dry.render();
        assert_eq!(
            dry.removed(),
            ["w1/demo-1/build", "w1/demo-2/build"],
            "{text}"
        );
        assert!(
            text.contains("would remove demo#1 w1/demo-1/build 6000 idle 3d, over the budget\n"),
            "{text}"
        );
        assert!(
            text.contains("skip w2/demo-3/build a turn or build within a day\n"),
            "{text}"
        );
        assert!(
            text.contains("skip w3/demo-5 unowned: no readable task.json\n"),
            "{text}"
        );
        assert!(
            text.contains("skip w3/demo-6 unowned: task.json names another directory\n"),
            "{text}"
        );
        assert!(!text.contains("demo-4"), "under the budget: {text}");
        assert!(
            text.ends_with("totals: would remove 2 directories, 12000 bytes; 3 skipped\n"),
            "{text}"
        );
        for (dir, _) in &trees {
            assert!(dir.join("build").exists(), "a dry run removes nothing");
        }
        let on = reclaim(&l, &trees, 3000, Reclaim::On, now);
        assert_eq!(on.removed(), dry.removed(), "the same set");
        assert!(on.render().contains("removed demo#2 w1/demo-2/build 6000"));
        for (dir, _) in &trees[..2] {
            assert!(!dir.join("build").exists());
            assert_eq!(
                std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
                "fn edited() {}"
            );
        }
        for dir in [&trees[2].0, &small, &orphan, &moved] {
            assert!(dir.join("build").exists(), "{}", dir.display());
        }
        assert!(reclaim(&l, &trees, 0, Reclaim::Off, now).lines.is_empty());
    }

    /// Rule 8: a symlinked build directory, or one leading out of its task directory, is
    /// refused, and what it points at stays.
    #[test]
    fn build_output_must_be_a_real_confined_directory() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let (dir, f) = tree(&l, "w1", 1, OLD);
        let elsewhere = d.path().join("precious");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("f"), vec![0u8; 9000]).unwrap();
        std::fs::remove_dir_all(dir.join("build")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dir.join("build")).unwrap();
        let on = reclaim(&l, &[(dir.clone(), f.clone())], 0, Reclaim::On, observed());
        assert_eq!(
            on.lines,
            [Line::Skip {
                path: "w1/demo-1/build".into(),
                reason: "a symlink or not a directory".into()
            }]
        );
        assert!(elsewhere.join("f").exists());
        // `build` pointing into the checkout: the same.
        std::fs::remove_file(dir.join("build")).unwrap();
        std::os::unix::fs::symlink(dir.join("src"), dir.join("build")).unwrap();
        let on = reclaim(&l, &[(dir.clone(), f)], 0, Reclaim::On, observed());
        assert_eq!(on.removed().len(), 0);
        assert!(dir.join("src/lib.rs").exists());
    }

    /// Rule 7: a held turn lock keeps the tree; the lock is taken before anything is
    /// judged, so a turn that runs just before it is seen (its log).
    #[test]
    fn the_turn_lock_comes_first() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let (dir, f) = tree(&l, "w1", 1, OLD);
        let trees = [(dir.clone(), f)];
        let held = FileLock::try_exclusive(&dir.join(TURN_LOCK))
            .unwrap()
            .unwrap();
        let on = reclaim(&l, &trees, 0, Reclaim::On, observed());
        assert_eq!(
            on.lines,
            [Line::Skip {
                path: "w1/demo-1/build".into(),
                reason: "in use by a turn".into()
            }]
        );
        drop(held);
        // A turn with an up-to-date build (no build output rewritten) just before the lock.
        let on = reclaim_with(&l, &trees, 0, Reclaim::On, observed(), |task| {
            let held = FileLock::try_exclusive(&task.join(TURN_LOCK))
                .unwrap()
                .unwrap();
            std::fs::write(task.join("log/turn-2.out"), "cargo build: Fresh").unwrap();
            drop(held);
        });
        assert_eq!(on.removed().len(), 0, "{}", on.render());
        assert!(dir.join("build").exists());
    }

    /// A task directory outside `work_root`, with a build to lose and a lock and a task file
    /// that would let it through: `<outside>/demo-1`.
    fn outside_tree(d: &Path, seat: &str) -> PathBuf {
        let l = Layout::new(d.join("elsewhere").display().to_string()).unwrap();
        let (dir, _) = tree(&l, seat, 1, OLD);
        dir
    }

    fn untouched(dir: &Path) {
        assert!(dir.join("build/debug/blob").exists(), "{}", dir.display());
        assert_eq!(
            std::fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
            "fn edited() {}"
        );
    }

    /// Review 6123735075 (P1, probe 1): a task directory, or its seat directory, that is a
    /// symlink out of `work_root` is refused in both modes; nothing is created or removed
    /// out there. The root is reached through a symlinked ancestor, as `/var` is on macOS,
    /// and the candidates are spelled as production lists them, from `layout.root()` (#689).
    #[test]
    fn a_symlinked_task_or_seat_directory_is_refused() {
        let d = tempfile::tempdir().unwrap();
        // `<given>/link -> <given>/real`; `<work_root>` is `<given>/link/work`.
        let real = d.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, d.path().join("link")).unwrap();
        let given = d.path().join("link/work");
        let l = Layout::new(given.display().to_string()).unwrap();
        let root = l.root();
        assert_eq!(
            root,
            real.canonicalize().unwrap().join("work").as_path(),
            "the symlinked ancestor is resolved"
        );
        // `<work_root>/w1/demo-1 -> <outside>/w1/demo-1`.
        let outside = outside_tree(d.path(), "w1");
        std::fs::remove_file(outside.join(TURN_LOCK)).unwrap();
        std::fs::create_dir_all(root.join("w1")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("w1/demo-1")).unwrap();
        // `<work_root>/w2 -> <outside>/w2`.
        let outside_seat = outside_tree(d.path(), "w2");
        std::os::unix::fs::symlink(outside_seat.parent().unwrap(), root.join("w2")).unwrap();
        let trees = [
            (root.join("w1/demo-1"), None),
            (root.join("w2/demo-1"), None),
        ];
        for mode in [Reclaim::DryRun, Reclaim::On] {
            let r = reclaim(&l, &trees, 0, mode, observed());
            assert_eq!(r.removed().len(), 0, "{}", r.render());
            let reason = "a symlink or not a directory";
            assert_eq!(
                r.lines,
                [
                    Line::Skip {
                        path: "w1/demo-1".into(),
                        reason: reason.into()
                    },
                    Line::Skip {
                        path: "w2/demo-1".into(),
                        reason: reason.into()
                    },
                ],
                "{mode:?}: {}",
                r.render()
            );
            untouched(&outside);
            untouched(&outside_seat);
            assert!(
                !outside.join(TURN_LOCK).exists(),
                "no lock created out there"
            );
        }
    }

    /// Review 6123735075 (P1, probe 2): a `turn.lock` that is a symlink is neither followed
    /// nor written; a missing one is not created.
    #[test]
    fn the_turn_lock_is_never_created_followed_or_written() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let (dir, f) = tree(&l, "w1", 1, OLD);
        std::fs::remove_file(dir.join(TURN_LOCK)).unwrap();
        std::os::unix::fs::symlink(dir.join("src/lib.rs"), dir.join(TURN_LOCK)).unwrap();
        let trees = [(dir.clone(), f)];
        for mode in [Reclaim::DryRun, Reclaim::On] {
            let r = reclaim(&l, &trees, 0, mode, observed());
            assert!(
                r.render()
                    .contains("skip w1/demo-1 its turn lock is a symlink or unreadable\n"),
                "{}",
                r.render()
            );
        }
        untouched(&dir);
        std::fs::remove_file(dir.join(TURN_LOCK)).unwrap();
        let r = reclaim(&l, &trees, 0, Reclaim::DryRun, observed());
        assert!(
            r.render().contains("skip w1/demo-1 no turn lock\n"),
            "{}",
            r.render()
        );
        assert!(!dir.join(TURN_LOCK).exists(), "not created");
        // A task directory gone just before the lock stays gone.
        std::fs::write(dir.join(TURN_LOCK), "").unwrap();
        let r = reclaim_with(&l, &trees, 0, Reclaim::DryRun, observed(), |task| {
            std::fs::remove_dir_all(task).unwrap();
        });
        assert_eq!(r.removed().len(), 0);
        assert!(!dir.exists(), "not made again");
    }

    /// Review 6123735075 (P1, probe 3): what changes between the first look and the lock is
    /// seen under the lock: a `task.json` taken away, the task directory or its build
    /// swapped for a symlink. No action, in either mode.
    #[test]
    fn everything_is_checked_again_under_the_lock() {
        type Swap = fn(&Path, &Path);
        let swaps: [(&str, Swap); 3] = [
            ("unowned: no readable task.json", |task, _| {
                std::fs::rename(task.join("task.json"), task.join("task.removing.json")).unwrap();
            }),
            ("a symlink or not a directory", |task, outside| {
                std::fs::rename(task, task.with_extension("moved")).unwrap();
                std::os::unix::fs::symlink(outside, task).unwrap();
            }),
            ("a symlink or not a directory", |task, outside| {
                std::fs::rename(task.join(BUILD_DIR), task.join("build.moved")).unwrap();
                std::os::unix::fs::symlink(outside.join(BUILD_DIR), task.join(BUILD_DIR)).unwrap();
            }),
        ];
        for (i, (why, swap)) in swaps.into_iter().enumerate() {
            for mode in [Reclaim::DryRun, Reclaim::On] {
                let d = tempfile::tempdir().unwrap();
                let l = layout(&d);
                let (dir, f) = tree(&l, "w1", 1, OLD);
                let outside = outside_tree(&d.path().join("x"), "w1");
                let r = reclaim_with(&l, &[(dir.clone(), f)], 0, mode, observed(), |task| {
                    swap(task, &outside)
                });
                assert_eq!(r.removed().len(), 0, "swap {i} {mode:?}: {}", r.render());
                assert!(r.render().contains(why), "swap {i}: {}", r.render());
                untouched(&outside);
                let kept = if i == 1 {
                    dir.with_extension("moved")
                } else {
                    dir.clone()
                };
                assert!(
                    kept.join("build/debug/blob").exists() || kept.join("build.moved").exists(),
                    "swap {i} {mode:?}"
                );
            }
        }
    }

    /// Review 6124043474 (P2): a FIFO planted as `turn.lock` is refused at once; the pass
    /// does not wait for a writer.
    #[test]
    fn a_fifo_turn_lock_is_refused_without_blocking() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let (dir, f) = tree(&l, "w1", 1, OLD);
        let lock = dir.join(TURN_LOCK);
        std::fs::remove_file(&lock).unwrap();
        let c = std::ffi::CString::new(lock.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let trees = vec![(dir.clone(), f)];
        let root = d.path().to_path_buf();
        std::thread::spawn(move || {
            let l = Layout::new(root.display().to_string()).unwrap();
            let _ = tx.send(reclaim(&l, &trees, 0, Reclaim::DryRun, observed()));
        });
        let r = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the pass returned");
        assert!(
            r.render()
                .contains("skip w1/demo-1 its turn lock is not a file\n"),
            "{}",
            r.render()
        );
        untouched(&dir);
    }

    /// Review 6123977261 (P2): a turn trace that is there but cannot be read is uncertain
    /// evidence of use: no action. A trace directory that is not there is none.
    #[test]
    fn an_unreadable_turn_trace_is_no_action() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let l = layout(&d);
        let (dir, f) = tree(&l, "w1", 1, OLD);
        let trees = [(dir.clone(), f)];
        std::fs::set_permissions(dir.join("log"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = reclaim(&l, &trees, 0, Reclaim::On, observed());
        std::fs::set_permissions(dir.join("log"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            r.render()
                .contains("skip w1/demo-1 its turn traces cannot be read\n"),
            "{}",
            r.render()
        );
        untouched(&dir);
        // No `log` at all: no evidence, judged on the rest.
        std::fs::remove_dir_all(dir.join("log")).unwrap();
        let r = reclaim(&l, &trees, 0, Reclaim::DryRun, observed());
        assert_eq!(r.removed(), ["w1/demo-1/build"], "{}", r.render());
    }
}
