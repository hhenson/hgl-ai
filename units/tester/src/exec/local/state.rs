//! The mutable state of packed steps. The unpacked artifacts are never run in
//! place: each attempt gets its own copy of the pack and build directories,
//! with the changes its declared prerequisites made. A step that is not
//! declared as a prerequisite, and an earlier attempt, leave nothing behind.
use crate::{
    exec::{Cancel, StepSpec, Workspace},
    lane::cleanup,
};
use std::{
    collections::BTreeMap,
    fs,
    io::{Error, ErrorKind, Result},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, PartialEq)]
enum Kind {
    Dir,
    Link(PathBuf),
    /// Inode, length and the two change times: any write or chmod differs.
    File(u64, u64, (i64, i64), (i64, i64)),
}
#[derive(Clone, PartialEq)]
struct Entry {
    kind: Kind,
    mode: u32,
}
type Tree = BTreeMap<PathBuf, Entry>;

/// What a finished step changed, still in its own workspace.
struct Changes {
    root: PathBuf,
    written: Tree,
    removed: Vec<PathBuf>,
}

/// Steps by name. `started` holds each workspace as its attempt found it.
#[derive(Default)]
pub struct States {
    started: Mutex<BTreeMap<String, (PathBuf, Tree)>>,
    finished: Mutex<BTreeMap<String, Arc<std::result::Result<Changes, String>>>>,
}

impl Drop for States {
    // A step whose supervision was lost is in `started`: it may still run.
    fn drop(&mut self) {
        for state in self.finished.get_mut().unwrap().values() {
            if let Ok(changes) = &**state {
                discard(&changes.root);
            }
        }
    }
}

impl States {
    pub fn attempt(&self, ws: &Workspace, step: &StepSpec, cancel: &Cancel) -> Result<Workspace> {
        let scratch = Path::new(step.scratch.as_ref().ok_or(ErrorKind::InvalidInput)?);
        let root = scratch.with_extension("run");
        self.started.lock().unwrap().remove(&step.name);
        for dir in [scratch, &root] {
            cleanup::task(dir)?;
            fs::create_dir(dir)?;
        }
        let mut modes = BTreeMap::new();
        for (from, name) in [(&ws.src, "pack"), (&ws.build, "output")] {
            let tree = scan(Path::new(from), false)?;
            write(Path::new(from), &tree, &root.join(name), &mut modes, cancel)?;
        }
        for name in &step.after {
            // An omitted or skipped prerequisite left no state.
            let Some(state) = self.finished.lock().unwrap().get(name).cloned() else {
                continue;
            };
            let changes = (*state)
                .as_ref()
                .map_err(|e| Error::other(format!("the state of {name}: {e}")))?;
            for path in &changes.removed {
                cleanup::task(&root.join(path))?;
                modes.retain(|p, _| !p.starts_with(root.join(path)));
            }
            write(&changes.root, &changes.written, &root, &mut modes, cancel)?;
        }
        // A directory its owner cannot write gets its mode after its entries.
        for (dir, mode) in modes.iter().rev() {
            fs::set_permissions(dir, fs::Permissions::from_mode(*mode))?;
        }
        let tree = scan(&root, true)?;
        let dir = |name| root.join(name).display().to_string();
        let own = Workspace {
            src: dir("pack"),
            build: dir("output"),
            tmp: ws.tmp.clone(),
        };
        self.started
            .lock()
            .unwrap()
            .insert(step.name.clone(), (root, tree));
        Ok(own)
    }

    /// The step has ended. Keep its changes if another step builds on them.
    pub fn settle(&self, step: &str, keep: bool) {
        let Some((root, before)) = self.started.lock().unwrap().remove(step) else {
            return;
        };
        if !keep {
            return discard(&root);
        }
        let changes = scan(&root, false).map(|after| Changes {
            removed: before
                .keys()
                .filter(|p| !after.contains_key(*p))
                .cloned()
                .collect(),
            written: after
                .into_iter()
                .filter(|(p, e)| before.get(p) != Some(e))
                .collect(),
            root,
        });
        self.finished
            .lock()
            .unwrap()
            .insert(step.into(), Arc::new(changes.map_err(|e| e.to_string())));
    }
}

fn discard(root: &Path) {
    if let Err(e) = cleanup::task(root) {
        tracing::warn!(%e, root = %root.display(), "could not remove a step's workspace");
    }
}

fn chmod(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// Every directory, link and file below `root`, parents first. A directory
/// closed to its owner is opened to read it, and closed again if `restore`.
fn scan(root: &Path, restore: bool) -> Result<Tree> {
    let mut tree = Tree::new();
    let mut dirs = vec![PathBuf::new()];
    let mut opened = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let path = dir.join(entry.file_name());
            let meta = entry.metadata()?;
            let mode = meta.mode() & 0o7777;
            let kind = if meta.is_dir() {
                if mode & 0o700 != 0o700 {
                    chmod(&entry.path(), mode | 0o700)?;
                    opened.push((entry.path(), mode));
                }
                dirs.push(path.clone());
                Kind::Dir
            } else if meta.is_symlink() {
                Kind::Link(fs::read_link(entry.path())?)
            } else if meta.is_file() {
                Kind::File(
                    meta.ino(),
                    meta.len(),
                    (meta.mtime(), meta.mtime_nsec()),
                    (meta.ctime(), meta.ctime_nsec()),
                )
            } else {
                // A socket or pipe has no state without its process.
                continue;
            };
            tree.insert(path, Entry { kind, mode });
        }
    }
    if restore {
        for (dir, mode) in opened.iter().rev() {
            chmod(dir, *mode)?;
        }
    }
    Ok(tree)
}

/// Copy the entries of `tree` from below `from` to below `to`.
fn write(
    from: &Path,
    tree: &Tree,
    to: &Path,
    modes: &mut BTreeMap<PathBuf, u32>,
    cancel: &Cancel,
) -> Result<()> {
    fs::create_dir_all(to)?;
    for (path, entry) in tree {
        if cancel.is_cancelled() {
            return Err(Error::other("stopped"));
        }
        let (source, dest) = (from.join(path), to.join(path));
        let old = dest.symlink_metadata();
        if old.is_ok_and(|m| !(m.is_dir() && entry.kind == Kind::Dir)) {
            cleanup::task(&dest)?;
            modes.retain(|p, _| !p.starts_with(&dest));
        }
        match &entry.kind {
            Kind::Dir => {
                fs::create_dir_all(&dest)?;
                modes.insert(dest, entry.mode);
            }
            Kind::Link(target) => {
                // A link to its own workspace keeps its place in this one.
                let target = target
                    .strip_prefix(from)
                    .map_or_else(|_| target.clone(), |rel| to.join(rel));
                std::os::unix::fs::symlink(target, &dest)?;
            }
            Kind::File(_, _, (sec, nsec), _) => copy(&source, &dest, entry.mode, *sec, *nsec)?,
        }
    }
    Ok(())
}

/// The filesystem shares the bytes where it can.
fn copy(from: &Path, to: &Path, mode: u32, sec: i64, nsec: i64) -> Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    match fs::copy(from, to) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied && mode & 0o400 == 0 => {
            // A step can leave a file that its owner cannot read.
            chmod(from, mode | 0o400)?;
            fs::copy(from, to)?;
            chmod(to, mode)?;
        }
        result => drop(result?),
    }
    let time = Timespec {
        tv_sec: sec,
        tv_nsec: nsec as _,
    };
    let times = Timestamps {
        last_access: time,
        last_modification: time,
    };
    Ok(utimensat(CWD, to, &times, AtFlags::empty())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct Run {
        dir: tempfile::TempDir,
        ws: Workspace,
        states: States,
    }

    impl Run {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let make = |name: &str| {
                let path = dir.path().join(name);
                fs::create_dir(&path).unwrap();
                path.display().to_string()
            };
            let ws = Workspace {
                src: make("pack"),
                build: make("out"),
                tmp: make("tmp"),
            };
            fs::create_dir(dir.path().join("pack/data")).unwrap();
            for name in ["one", "two"] {
                fs::write(dir.path().join("pack/data").join(name), "packed").unwrap();
            }
            Self {
                dir,
                ws,
                states: States::default(),
            }
        }

        fn attempt(&self, index: usize, name: &str, after: &[&str]) -> Workspace {
            let step = StepSpec {
                log_budget: 0,
                limit_slice: false,
                track_profile: false,
                slice: None,
                scratch: Some(crate::exec::step_tmp(&self.ws.tmp, index)),
                after: after.iter().map(|s| (*s).to_owned()).collect(),
                name: name.into(),
                script: String::new(),
                cwd: String::new(),
                env: vec![],
                mem_bytes: 0,
                time: std::time::Duration::ZERO,
                address_limit: false,
                macos_debug: false,
            };
            self.states
                .attempt(&self.ws, &step, &Cancel::default())
                .unwrap()
        }
    }

    fn read(ws: &Workspace, name: &str) -> Option<String> {
        fs::read_to_string(Path::new(&ws.src).join(name)).ok()
    }

    #[test]
    fn an_attempt_sees_only_the_pack_and_its_declared_prerequisites() {
        let run = Run::new();
        let a = run.attempt(0, "a", &[]);
        let src = Path::new(&a.src);
        fs::write(src.join("data/one"), "changed").unwrap();
        fs::remove_file(src.join("data/two")).unwrap();
        fs::create_dir(src.join("made")).unwrap();
        fs::write(src.join("made/locked"), "made").unwrap();
        symlink(src.join("made"), src.join("link")).unwrap();
        fs::write(Path::new(&a.build).join("built"), "a").unwrap();
        chmod(&src.join("made/locked"), 0).unwrap();
        chmod(&src.join("made"), 0o500).unwrap();
        run.states.settle("a", true);

        // A sibling that also changed the pack, and one that saw neither.
        let b = run.attempt(1, "b", &[]);
        assert_eq!(read(&b, "data/one").unwrap(), "packed");
        assert_eq!(read(&b, "data/two").unwrap(), "packed");
        assert!(read(&b, "made/locked").is_none());
        fs::write(Path::new(&b.src).join("only-b"), "b").unwrap();
        run.states.settle("b", true);

        let c = run.attempt(2, "c", &["a", "b", "never-ran"]);
        assert_eq!(read(&c, "data/one").unwrap(), "changed");
        assert!(read(&c, "data/two").is_none());
        assert_eq!(read(&c, "only-b").unwrap(), "b");
        let made = Path::new(&c.src).join("made");
        assert_eq!(made.metadata().unwrap().mode() & 0o777, 0o500);
        let locked = made.join("locked");
        assert_eq!(locked.metadata().unwrap().mode() & 0o777, 0);
        assert_eq!(fs::read_link(Path::new(&c.src).join("link")).unwrap(), made);
        assert!(Path::new(&c.build).join("built").is_file());
        // Only c's own changes count as c's, not those it was given.
        run.states.settle("c", true);
        let own = run.states.finished.lock().unwrap()["c"].clone();
        let own = (*own).as_ref().unwrap_or_else(|e| panic!("{e}"));
        assert!(own.written.is_empty() && own.removed.is_empty());
        assert_eq!(
            fs::read_to_string(run.dir.path().join("pack/data/one")).unwrap(),
            "packed"
        );
        let tmp = PathBuf::from(&run.ws.tmp);
        drop(run.states);
        assert!(!tmp.join("s0.run").exists());
    }

    #[test]
    fn a_later_attempt_starts_clean_and_keeps_file_times() {
        let run = Run::new();
        let first = run.attempt(0, "a", &[]);
        fs::write(Path::new(&first.src).join("data/one"), "changed").unwrap();
        fs::write(Path::new(&first.src).join("extra"), "").unwrap();
        fs::write(Path::new(&run.ws.tmp).join("s0/temporary"), "").unwrap();
        let second = run.attempt(0, "a", &[]);
        assert_eq!(first, second);
        assert_eq!(read(&second, "data/one").unwrap(), "packed");
        assert!(read(&second, "extra").is_none());
        assert!(!Path::new(&run.ws.tmp).join("s0/temporary").exists());
        let time = |p: &Path| p.join("data/one").metadata().unwrap().modified().unwrap();
        assert_eq!(
            time(Path::new(&second.src)),
            time(Path::new(&run.ws.src)),
            "a copy keeps the packed time"
        );
        run.states.settle("a", false);
        assert!(!Path::new(&second.src).exists());
    }
}
