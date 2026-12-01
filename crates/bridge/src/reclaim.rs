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

use crate::lock::{FileLock, TURN_LOCK};

/// A task tree's build output: the turn's `CARGO_TARGET_DIR` (crates/bridge/src/turn.rs) and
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

fn modified(p: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok()
}

/// The tree's last turn or build: the newest of its [`TRACES`], their entries, and
/// `task.json`. Not the turn lock: taking it writes it, the pass's own take included.
pub fn last_use(task: &Path) -> Option<SystemTime> {
    let mut newest = modified(&task.join("task.json"));
    for t in TRACES {
        let d = task.join(t);
        newest = newest.max(modified(&d));
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                newest = newest.max(modified(&e.path()));
            }
        }
    }
    newest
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
    for (dir, file) in trees {
        // Rule 7: only a task directory its own readable `task.json` names.
        let Some(f) = file else {
            report
                .lines
                .push(skip(dir, "unowned: no readable task.json"));
            continue;
        };
        let named = layout
            .task_dir(&f.seat, &f.task(), f.review)
            .is_ok_and(|d| d == *dir);
        if !named {
            report
                .lines
                .push(skip(dir, "unowned: task.json names another directory"));
            continue;
        }
        // Rule 8: the build directory, real and confined.
        let build = dir.join(BUILD_DIR);
        match std::fs::symlink_metadata(&build) {
            Err(_) => continue,
            Ok(m) if m.file_type().is_symlink() => {
                report.lines.push(skip(&build, "a symlink, not followed"));
                continue;
            }
            Ok(m) if !m.is_dir() => {
                report.lines.push(skip(&build, "not a directory"));
                continue;
            }
            Ok(_) => {}
        }
        let confined = match (build.canonicalize(), dir.canonicalize()) {
            (Ok(b), Ok(d)) => b.starts_with(&d) && b != d && !b.starts_with(d.join("src")),
            _ => false,
        };
        if !confined {
            report
                .lines
                .push(skip(&build, "not confined to its task directory"));
            continue;
        }
        before_lock(dir);
        // Rule 7: judged and removed under the turn lock, taken first.
        let guard = match FileLock::try_exclusive(&dir.join(TURN_LOCK)) {
            Ok(Some(g)) => g,
            _ => {
                report.lines.push(skip(&build, "in use by a turn"));
                continue;
            }
        };
        let bytes = hgl_ai_tree::dir_size(&build);
        if bytes <= budget {
            continue;
        }
        let idle = last_use(dir)
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or(Duration::ZERO);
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
        drop(guard);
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

    const OLD: Duration = Duration::from_secs(3 * 86_400 + 3600);

    fn set_age(p: &Path, age: Duration) {
        let t = SystemTime::now() - age;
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
        let now = SystemTime::now();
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
        trees.push((moved.clone(), Some(task_file("w3", 7))));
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
        let on = reclaim(
            &l,
            &[(dir.clone(), f.clone())],
            0,
            Reclaim::On,
            SystemTime::now(),
        );
        assert_eq!(
            on.lines,
            [Line::Skip {
                path: "w1/demo-1/build".into(),
                reason: "a symlink, not followed".into()
            }]
        );
        assert!(elsewhere.join("f").exists());
        // `build` pointing into the checkout: the same.
        std::fs::remove_file(dir.join("build")).unwrap();
        std::os::unix::fs::symlink(dir.join("src"), dir.join("build")).unwrap();
        let on = reclaim(&l, &[(dir.clone(), f)], 0, Reclaim::On, SystemTime::now());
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
        let on = reclaim(&l, &trees, 0, Reclaim::On, SystemTime::now());
        assert_eq!(
            on.lines,
            [Line::Skip {
                path: "w1/demo-1/build".into(),
                reason: "in use by a turn".into()
            }]
        );
        drop(held);
        // A turn with an up-to-date build (no build output rewritten) just before the lock.
        let on = reclaim_with(&l, &trees, 0, Reclaim::On, SystemTime::now(), |task| {
            let held = FileLock::try_exclusive(&task.join(TURN_LOCK))
                .unwrap()
                .unwrap();
            std::fs::write(task.join("log/turn-2.out"), "cargo build: Fresh").unwrap();
            drop(held);
        });
        assert_eq!(on.removed().len(), 0, "{}", on.render());
        assert!(dir.join("build").exists());
    }
}
