//! Disk use under `work_root` (hgl-ai#538): its largest directories, for the low-disk alert,
//! and the reclaim of task trees' build output over `[limits] target_budget_gb` in the
//! daily report. Names are relative to `work_root`.
//!
//! Only a task tree's [`BUILD_DIR`] is ever removed: the turn's `CARGO_TARGET_DIR`, where
//! `hgl-ai build run` also writes its recipe outputs (`build/target`, `build/intermediates`).
//! It holds nothing but build output, so no salvage is owed; a checkout (`src`), a clone,
//! the salvage directory or any other directory is never a candidate, whatever it holds
//! (review 6122762587).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hgl_ai_config::Reclaim;
use hgl_ai_tree::stale::human_bytes;

use crate::lock::{FileLock, TURN_LOCK};

/// Directories named in a low-disk alert.
pub const LARGEST: usize = 8;
/// A task tree's build output: the turn's `CARGO_TARGET_DIR` (crates/bridge/src/turn.rs).
pub const BUILD_DIR: &str = "build";
/// What a turn or a build in a task tree leaves behind each time, cache hits included: the
/// turn's logs and prompt, and `hgl-ai build run`'s logs. Their newest entry is the tree's
/// last use, as a `Fresh` cargo build rewrites nothing under the build directory.
const USE_TRACES: [&str; 3] = ["log", "prompts", "build-logs"];
/// Build output used this recently is left alone.
pub const BUILD_QUIET: Duration = Duration::from_secs(86_400);

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

fn dirs(p: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(p) else {
        return Vec::new();
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// The largest directories two levels below `root` (`<seat>/<task>`, `clones/<repo>`, or
/// whatever else is there), largest first; a first-level directory with nothing below it
/// counts whole.
pub fn largest(root: &Path, n: usize) -> Vec<(String, u64)> {
    let mut sizes = Vec::new();
    for top in dirs(root) {
        let below = dirs(&top);
        if below.is_empty() {
            sizes.push((rel(root, &top), hgl_ai_tree::dir_size(&top)));
        }
        for d in below {
            sizes.push((rel(root, &d), hgl_ai_tree::dir_size(&d)));
        }
    }
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sizes.truncate(n);
    sizes
}

pub fn render_largest(l: &[(String, u64)]) -> String {
    if l.is_empty() {
        return "none".into();
    }
    l.iter()
        .map(|(name, b)| format!("{name} {}", human_bytes(*b)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn modified(p: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok()
}

/// The size of `dir` and the newest modification under it, the directory itself and every
/// entry below (symlinks not followed). Cargo rewrites the artifacts and fingerprints it
/// rebuilds, while `.rustc_info.json`, `CACHEDIR.TAG` and the root's mtime can stay as
/// they were (review 6122726536).
pub fn usage(dir: &Path) -> (u64, Option<SystemTime>) {
    let mut bytes = 0;
    let mut newest = modified(dir);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if let Ok(t) = m.modified() {
                newest = newest.max(Some(t));
            }
            if m.is_dir() {
                stack.push(e.path());
            } else {
                bytes += m.len();
            }
        }
    }
    (bytes, newest)
}

/// The task tree's last turn or build: the newest of its [`USE_TRACES`] and their entries,
/// and `task.json`. Not the turn lock: taking it writes it, the pass's own take included.
pub fn last_turn(task: &Path) -> Option<SystemTime> {
    let mut newest = modified(&task.join("task.json"));
    for t in USE_TRACES {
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

/// One build directory over the budget and what the pass did with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Over {
    pub name: String,
    pub bytes: u64,
    pub outcome: &'static str,
}

/// The reclaim of the build directories of the task trees `tasks` over `budget` bytes. Each
/// is judged and removed under its tree's turn lock, taken first (review 6122837434): one
/// a turn holds, or used within [`BUILD_QUIET`] by its contents or the tree's last turn,
/// is kept; the others are listed (`dry-run`) or removed (`on`). Blocking: run it off the
/// runtime.
pub fn reclaim_builds(
    root: &Path,
    tasks: &[PathBuf],
    budget: u64,
    mode: Reclaim,
    now: SystemTime,
) -> Vec<Over> {
    reclaim_with(root, tasks, budget, mode, now, |_| {})
}

/// [`reclaim_builds`], with `before_lock` run on each task tree just before its turn lock is
/// taken (a test's turn runs there).
fn reclaim_with(
    root: &Path,
    tasks: &[PathBuf],
    budget: u64,
    mode: Reclaim,
    now: SystemTime,
    mut before_lock: impl FnMut(&Path),
) -> Vec<Over> {
    if mode == Reclaim::Off {
        return Vec::new();
    }
    let mut out = Vec::new();
    for task in tasks {
        let dir = task.join(BUILD_DIR);
        // A real directory only: a symlink could lead out of the tree.
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        before_lock(task);
        let name = rel(root, &dir);
        // Held from before the measurement through the removal: no turn starts, builds or
        // ends in between. A turn takes the same lock (`FileLock::turn`).
        let guard = match FileLock::try_exclusive(&task.join(TURN_LOCK)) {
            Ok(Some(g)) => g,
            _ => {
                let bytes = hgl_ai_tree::dir_size(&dir);
                if bytes > budget {
                    out.push(Over {
                        name,
                        bytes,
                        outcome: "in use by a turn; kept",
                    });
                }
                continue;
            }
        };
        let (bytes, newest) = usage(&dir);
        if bytes <= budget {
            continue;
        }
        let used = newest.max(last_turn(task));
        let recent = used
            .and_then(|t| now.duration_since(t).ok())
            .is_none_or(|age| age < BUILD_QUIET);
        let outcome = if recent {
            "used in the last day; kept"
        } else if mode == Reclaim::DryRun {
            "would be removed (dry run)"
        } else {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => "removed",
                Err(e) => {
                    tracing::warn!(dir = %dir.display(), "removing a build directory: {e}");
                    "removal failed"
                }
            }
        };
        drop(guard);
        out.push(Over {
            name,
            bytes,
            outcome,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: Duration = Duration::from_secs(3 * 86_400);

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
                if e.path().is_dir() {
                    stack.push(e.path());
                }
                all.push(e.path());
            }
        }
        for e in all.iter().rev() {
            set_age(e, age);
        }
        set_age(p, age);
    }

    /// A task tree whose build directory holds `bytes` of cargo output and both recipe
    /// outputs; everything in it last used `age` ago.
    fn tree(root: &Path, rel: &str, bytes: usize, age: Duration) -> PathBuf {
        let t = root.join(rel);
        let b = t.join(BUILD_DIR);
        for d in [
            "debug",
            "target/debug",
            "intermediates/obj",
            "../log",
            "../src",
        ] {
            std::fs::create_dir_all(b.join(d)).unwrap();
        }
        std::fs::write(
            b.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        std::fs::write(b.join("debug/blob"), vec![0u8; bytes]).unwrap();
        std::fs::write(b.join("target/debug/out"), vec![0u8; bytes]).unwrap();
        std::fs::write(b.join("intermediates/obj/o"), vec![0u8; bytes]).unwrap();
        std::fs::write(t.join("task.json"), "{}").unwrap();
        std::fs::write(t.join("log/turn-1.out"), "x").unwrap();
        std::fs::write(t.join("src/lib.rs"), "fn edited() {}").unwrap();
        age_all(&t, age);
        t
    }

    #[test]
    fn largest_names_second_level_dirs() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        std::fs::create_dir_all(r.join("w1/demo-1/src")).unwrap();
        std::fs::write(r.join("w1/demo-1/src/f"), vec![0u8; 3000]).unwrap();
        std::fs::create_dir_all(r.join("w1/demo-2")).unwrap();
        std::fs::write(r.join("w1/demo-2/f"), vec![0u8; 1000]).unwrap();
        std::fs::create_dir_all(r.join("calibration")).unwrap();
        std::fs::write(r.join("calibration/f"), vec![0u8; 5000]).unwrap();
        let l = largest(r, 2);
        assert_eq!(
            l.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["calibration", "w1/demo-1"]
        );
        assert!(render_largest(&l).starts_with("calibration 5 kB, w1/demo-1"));
    }

    /// Review 6122762587, P1: a checkout, a clone or salvage is never a candidate, though it
    /// holds a `CACHEDIR.TAG`; only the tree's build directory, recipe outputs included
    /// (P2), is measured and removed.
    #[test]
    fn only_a_trees_build_directory_is_reclaimed() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = tree(r, "w1/demo-1", 2000, OLD);
        // Tagged directories that are not build output.
        for p in [
            "w1/demo-1/src",
            "clones/demo",
            "salvage/w1-demo-1",
            "calibration/target",
        ] {
            std::fs::create_dir_all(r.join(p)).unwrap();
            std::fs::write(r.join(p).join("CACHEDIR.TAG"), "Signature").unwrap();
            std::fs::write(r.join(p).join("big"), vec![0u8; 9000]).unwrap();
            age_all(&r.join(p), OLD);
        }
        let tasks = [t.clone(), r.join("w1/demo-1/src")];
        let dry = reclaim_builds(r, &tasks, 1000, Reclaim::DryRun, SystemTime::now());
        assert_eq!(
            dry,
            [Over {
                name: "w1/demo-1/build".into(),
                bytes: 6000 + "Signature: 8a477f597d28d172789f06886806bc55".len() as u64,
                outcome: "would be removed (dry run)",
            }],
            "the three outputs counted; src, clones, salvage never listed"
        );
        let on = reclaim_builds(r, &tasks, 1000, Reclaim::On, SystemTime::now());
        assert_eq!(on[0].outcome, "removed");
        assert!(!t.join(BUILD_DIR).exists());
        assert_eq!(
            std::fs::read_to_string(t.join("src/lib.rs")).unwrap(),
            "fn edited() {}"
        );
        for p in [
            "w1/demo-1/src/big",
            "clones/demo/big",
            "salvage/w1-demo-1/big",
            "calibration/target/big",
        ] {
            assert!(r.join(p).exists(), "{p}");
        }
        assert!(reclaim_builds(r, &tasks, 1000, Reclaim::Off, SystemTime::now()).is_empty());
    }

    #[test]
    fn a_symlinked_build_directory_is_not_followed() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = r.join("w1/demo-1");
        std::fs::create_dir_all(&t).unwrap();
        let elsewhere = r.join("precious");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("f"), vec![0u8; 5000]).unwrap();
        std::os::unix::fs::symlink(&elsewhere, t.join(BUILD_DIR)).unwrap();
        age_all(&elsewhere, OLD);
        assert!(reclaim_builds(r, &[t], 0, Reclaim::On, SystemTime::now()).is_empty());
        assert!(elsewhere.join("f").exists());
    }

    /// Review 6122726536: a rebuild rewrites artifacts below the root and leaves the markers
    /// and the root's mtime as they were. Such a directory was used and is kept.
    #[test]
    fn a_rebuild_below_the_root_keeps_the_build_directory() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = tree(r, "w1/demo-1", 2000, OLD);
        std::fs::write(t.join("build/debug/blob"), vec![1u8; 2000]).unwrap();
        for p in ["build/debug", "build", "build/CACHEDIR.TAG"] {
            set_age(&t.join(p), OLD);
        }
        let on = reclaim_builds(
            r,
            std::slice::from_ref(&t),
            1000,
            Reclaim::On,
            SystemTime::now(),
        );
        assert_eq!(on[0].outcome, "used in the last day; kept");
        assert!(t.join(BUILD_DIR).exists());
    }

    /// Review 6122854441: an up-to-date (`Fresh`) cargo build in a turn rewrites nothing
    /// under the build directory; the turn's log is its trace, and the build is kept.
    #[test]
    fn a_turn_with_a_fresh_build_keeps_the_build_directory() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = tree(r, "w1/demo-1", 2000, OLD);
        let now = SystemTime::now();
        let dry = reclaim_builds(r, std::slice::from_ref(&t), 1000, Reclaim::DryRun, now);
        assert_eq!(dry[0].outcome, "would be removed (dry run)");
        // Today's turn: its log is new, the build directory untouched.
        std::fs::write(t.join("log/turn-2.out"), "cargo build: Fresh").unwrap();
        let on = reclaim_builds(r, std::slice::from_ref(&t), 1000, Reclaim::On, now);
        assert_eq!(on[0].outcome, "used in the last day; kept");
        // `hgl-ai build run` in the tree: its log directory is the trace.
        age_all(&t, OLD);
        std::fs::create_dir_all(t.join("build-logs/20261201-000000-abcdef")).unwrap();
        let on = reclaim_builds(r, std::slice::from_ref(&t), 1000, Reclaim::On, now);
        assert_eq!(on[0].outcome, "used in the last day; kept");
        assert!(t.join(BUILD_DIR).exists());
    }

    /// Review 6122837434: a turn that builds and ends after the pass lists the tree and
    /// before it takes the lock. The lock comes first, so the build is seen.
    #[test]
    fn a_build_just_before_the_lock_is_seen() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = tree(r, "w1/demo-1", 2000, OLD);
        let on = reclaim_with(
            r,
            std::slice::from_ref(&t),
            1000,
            Reclaim::On,
            SystemTime::now(),
            |task| {
                // The turn: lock, rebuild an artifact, unlock; its log aged, as if unwritten.
                let held = FileLock::try_exclusive(&task.join(TURN_LOCK))
                    .unwrap()
                    .unwrap();
                std::fs::write(task.join("build/debug/blob"), vec![1u8; 2000]).unwrap();
                for p in ["build/debug", "build"] {
                    set_age(&task.join(p), OLD);
                }
                drop(held);
            },
        );
        assert_eq!(on[0].outcome, "used in the last day; kept");
        assert!(t.join(BUILD_DIR).exists());
    }

    #[test]
    fn a_held_turn_lock_keeps_the_build_directory() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = tree(r, "w1/demo-1", 2000, OLD);
        let held = FileLock::try_exclusive(&t.join(TURN_LOCK))
            .unwrap()
            .unwrap();
        let on = reclaim_builds(
            r,
            std::slice::from_ref(&t),
            1000,
            Reclaim::On,
            SystemTime::now(),
        );
        assert_eq!(on[0].outcome, "in use by a turn; kept");
        drop(held);
        // Below the budget: nothing to report.
        assert!(reclaim_builds(r, &[t], 1_000_000, Reclaim::On, SystemTime::now()).is_empty());
    }
}
