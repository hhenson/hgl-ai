//! Disk use under `work_root` (hgl-ai#538): its largest directories, for the low-disk alert,
//! and the reclaim of cargo target directories over `[limits] target_budget_gb` in the
//! daily report. Names are relative to `work_root`.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hgl_ai_config::Reclaim;
use hgl_ai_tree::stale::human_bytes;

use crate::lock::{FileLock, TURN_LOCK};

/// Directories named in a low-disk alert.
pub const LARGEST: usize = 8;
/// How deep below `work_root` target directories are looked for: `<seat>/<task>/build`.
const TARGET_DEPTH: usize = 3;
/// A target directory cargo used this recently is left alone.
pub const TARGET_QUIET: Duration = Duration::from_secs(86_400);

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

/// Cargo target directories (they hold `CACHEDIR.TAG`) up to [`TARGET_DEPTH`] below `root`.
pub fn targets(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut level = vec![root.to_path_buf()];
    for _ in 0..TARGET_DEPTH {
        let mut next = Vec::new();
        for d in level {
            for c in dirs(&d) {
                if c.join("CACHEDIR.TAG").is_file() {
                    out.push(c);
                } else {
                    next.push(c);
                }
            }
        }
        level = next;
    }
    out.sort();
    out
}

/// The size of `dir` and the newest modification under it, the directory itself and every
/// entry below (symlinks not followed). Cargo rewrites the artifacts and fingerprints it
/// rebuilds, while `.rustc_info.json`, `CACHEDIR.TAG` and the root's mtime can stay as
/// they were (review 6122726536), so only the whole tree tells when it was last built.
pub fn usage(dir: &Path) -> (u64, Option<SystemTime>) {
    let mut bytes = 0;
    let mut newest = std::fs::symlink_metadata(dir)
        .and_then(|m| m.modified())
        .ok();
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

/// One target directory over the budget and what the pass did with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Over {
    pub name: String,
    pub bytes: u64,
    pub outcome: &'static str,
}

/// The reclaim of target directories over `budget` bytes. A directory in a task tree whose
/// turn lock is held, or that cargo used within [`TARGET_QUIET`], is kept; the others are
/// listed (`dry-run`) or removed (`on`). Blocking: run it off the runtime.
pub fn reclaim_targets(root: &Path, budget: u64, mode: Reclaim, now: SystemTime) -> Vec<Over> {
    reclaim_with(root, budget, mode, now, |_| {})
}

/// [`reclaim_targets`], with `before_lock` run on each directory just before its turn lock
/// is taken (a test's turn builds there).
fn reclaim_with(
    root: &Path,
    budget: u64,
    mode: Reclaim,
    now: SystemTime,
    mut before_lock: impl FnMut(&Path),
) -> Vec<Over> {
    if mode == Reclaim::Off {
        return Vec::new();
    }
    let mut out = Vec::new();
    for dir in targets(root) {
        before_lock(&dir);
        // A turn in the task tree holds its lock. Taken before the measurement and held
        // through the removal (review 6122837434): no turn builds between the two.
        let lock = dir.parent().map(|p| p.join(TURN_LOCK));
        let guard = match lock.filter(|l| l.is_file()) {
            Some(l) => match FileLock::try_exclusive(&l) {
                Ok(Some(g)) => Some(g),
                _ => {
                    let bytes = hgl_ai_tree::dir_size(&dir);
                    if bytes > budget {
                        out.push(Over {
                            name: rel(root, &dir),
                            bytes,
                            outcome: "in use by a turn; kept",
                        });
                    }
                    continue;
                }
            },
            None => None,
        };
        let (bytes, newest) = usage(&dir);
        if bytes <= budget {
            continue;
        }
        let recent = newest
            .and_then(|t| now.duration_since(t).ok())
            .is_none_or(|age| age < TARGET_QUIET);
        let outcome = if recent {
            "used in the last day; kept"
        } else if mode == Reclaim::DryRun {
            "would be removed (dry run)"
        } else {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => "removed",
                Err(e) => {
                    tracing::warn!(dir = %dir.display(), "removing a target directory: {e}");
                    "removal failed"
                }
            }
        };
        drop(guard);
        out.push(Over {
            name: rel(root, &dir),
            bytes,
            outcome,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(root: &Path, rel: &str, bytes: usize, age: Duration) -> PathBuf {
        let d = root.join(rel);
        std::fs::create_dir_all(d.join("debug")).unwrap();
        std::fs::write(
            d.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        std::fs::write(d.join(".rustc_info.json"), "{}").unwrap();
        std::fs::write(d.join("debug/blob"), vec![0u8; bytes]).unwrap();
        set_age(&d, age, &[".rustc_info.json", "CACHEDIR.TAG", "debug/blob"]);
        d
    }

    /// `files` of `d`, `debug/` and `d` itself last modified `age` ago.
    fn set_age(d: &Path, age: Duration, files: &[&str]) {
        let t = SystemTime::now() - age;
        for f in files {
            std::fs::File::options()
                .write(true)
                .open(d.join(f))
                .unwrap()
                .set_modified(t)
                .unwrap();
        }
        for dir in [d.join("debug"), d.to_path_buf()] {
            std::fs::File::open(dir).unwrap().set_modified(t).unwrap();
        }
    }

    /// Review 6122726536: a rebuild rewrites artifacts below `debug/` and leaves the markers
    /// and the root as they were. Such a directory was used and is kept.
    #[test]
    fn a_rebuild_below_the_root_keeps_the_target_directory() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = target(r, "w1/demo-1/build", 4000, OLD);
        let (_, quiet) = usage(&t);
        assert!(SystemTime::now().duration_since(quiet.unwrap()).unwrap() > TARGET_QUIET);
        // An artifact rebuilt in place: the directories' mtimes do not change.
        std::fs::write(t.join("debug/blob"), vec![1u8; 4000]).unwrap();
        set_age(&t, OLD, &[".rustc_info.json", "CACHEDIR.TAG"]);
        let on = reclaim_targets(r, 1000, Reclaim::On, SystemTime::now());
        assert_eq!(on[0].outcome, "used in the last day; kept");
        assert!(t.exists());
    }

    const OLD: Duration = Duration::from_secs(3 * 86_400);

    /// Review 6122837434: a turn that builds and ends after the pass lists the directory
    /// and before it takes the lock. The measurement comes after the lock, so the build is
    /// seen and the directory kept.
    #[test]
    fn a_build_just_before_the_lock_is_seen() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let t = target(r, "w1/demo-1/build", 4000, OLD);
        std::fs::write(r.join("w1/demo-1").join(TURN_LOCK), "").unwrap();
        let on = reclaim_with(r, 1000, Reclaim::On, SystemTime::now(), |dir| {
            // The turn: lock, rebuild an artifact, unlock.
            let held = FileLock::try_exclusive(&dir.parent().unwrap().join(TURN_LOCK))
                .unwrap()
                .unwrap();
            std::fs::write(dir.join("debug/blob"), vec![1u8; 4000]).unwrap();
            set_age(dir, OLD, &[".rustc_info.json", "CACHEDIR.TAG"]);
            drop(held);
        });
        assert_eq!(on[0].outcome, "used in the last day; kept");
        assert!(t.exists());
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

    #[test]
    fn target_dirs_over_budget_are_listed_then_removed() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let big = target(r, "w1/demo-1/build", 4000, OLD);
        let small = target(r, "w1/demo-2/build", 100, OLD);
        let fresh = target(r, "w1/demo-3/build", 4000, Duration::ZERO);
        let loose = target(r, "calibration/target", 4000, OLD);
        // Deeper than a tree's build dir: the worktree's own, not looked at.
        let deep = target(r, "w1/demo-4/src/target", 4000, OLD);
        let now = SystemTime::now();
        assert!(reclaim_targets(r, 1000, Reclaim::Off, now).is_empty());
        let dry = reclaim_targets(r, 1000, Reclaim::DryRun, now);
        let names: Vec<(&str, &str)> = dry.iter().map(|o| (o.name.as_str(), o.outcome)).collect();
        assert_eq!(
            names,
            [
                ("calibration/target", "would be removed (dry run)"),
                ("w1/demo-1/build", "would be removed (dry run)"),
                ("w1/demo-3/build", "used in the last day; kept"),
            ]
        );
        assert!(big.exists() && loose.exists());
        // A turn holds demo-1's lock.
        let held = FileLock::try_exclusive(&r.join("w1/demo-1").join(TURN_LOCK))
            .unwrap()
            .unwrap();
        let on = reclaim_targets(r, 1000, Reclaim::On, now);
        let names: Vec<(&str, &str)> = on.iter().map(|o| (o.name.as_str(), o.outcome)).collect();
        assert_eq!(
            names,
            [
                ("calibration/target", "removed"),
                ("w1/demo-1/build", "in use by a turn; kept"),
                ("w1/demo-3/build", "used in the last day; kept"),
            ]
        );
        assert!(!loose.exists() && big.exists() && small.exists() && fresh.exists());
        assert!(deep.exists());
        drop(held);
        reclaim_targets(r, 1000, Reclaim::On, now);
        assert!(!big.exists());
        assert!(
            r.join("w1/demo-1").exists(),
            "only the target directory goes"
        );
    }
}
