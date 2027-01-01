//! The mutable state of packed steps. The unpacked artifacts are never run in
//! place: each attempt gets its own copy of the pack and build directories,
//! with the changes its declared prerequisites made. A step that is not
//! declared as a prerequisite, and an earlier attempt, leave nothing behind.
use crate::{
    exec::{Cancel, FileVersion, StepSpec, Workspace},
    lane::cleanup,
};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry as MapEntry},
    fs,
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, PartialEq)]
enum Kind {
    Dir,
    #[cfg(unix)]
    Link(PathBuf),
    /// Any write or chmod changes one of the times.
    File {
        #[cfg(windows)]
        digest: [u8; 32],
        id: (u64, u64),
        len: u64,
        mtime: (i64, i64),
        ctime: (i64, i64),
    },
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
    /// The directories of `written` that the step found, and did not make.
    found: BTreeSet<PathBuf>,
    /// Only the top of each removed tree.
    removed: Vec<PathBuf>,
}

/// The step that left each path which is not as the pack has it.
type Left = BTreeMap<PathBuf, Arc<str>>;

/// A workspace as its attempt found it.
struct Started {
    root: PathBuf,
    tree: Tree,
    /// Who left each link and directory, and which one it was.
    #[cfg(unix)]
    left: BTreeMap<PathBuf, (Arc<str>, Identity)>,
}

/// Tells an entry from another one with the same name and content. The inode can be used
/// again at once, so a link has its time too. That of a directory changes with its entries.
#[cfg(unix)]
type Identity = (u64, u64, Option<(i64, i64)>);
#[cfg(unix)]
fn identity(path: &Path) -> Result<Identity> {
    let meta = fs::symlink_metadata(path)?;
    let time = meta.is_symlink().then(|| (meta.ctime(), meta.ctime_nsec()));
    Ok((meta.dev(), meta.ino(), time))
}

/// Steps by name. `started` holds each workspace as its attempt found it.
#[derive(Default)]
pub struct States {
    started: Mutex<BTreeMap<String, Started>>,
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
    /// Only a successfully recorded empty change set lets a retry skip
    /// this prerequisite. A missing or unreadable workspace proves nothing.
    pub fn unchanged(&self, step: &str) -> bool {
        let finished = self.finished.lock().unwrap();
        matches!(finished.get(step).map(Arc::as_ref), Some(Ok(c))
            if c.written.is_empty() && c.removed.is_empty())
    }

    pub fn attempt(&self, ws: &Workspace, step: &StepSpec, cancel: &Cancel) -> Result<Workspace> {
        let scratch = Path::new(step.scratch.as_ref().ok_or(ErrorKind::InvalidInput)?);
        let root = scratch.with_extension("run");
        self.started.lock().unwrap().remove(&step.name);
        cleanup::task(scratch)?;
        cleanup::task(&root)?;
        let home = home(&root);
        cleanup::task(&home)?;
        fs::create_dir(scratch)?;
        #[cfg(unix)]
        if let Some(view) = &step.reuse {
            view.seed(cancel)?;
        }
        let started = self
            .fill(ws, step, &root, cancel)
            .inspect_err(|_| discard(&root))?;
        fs::create_dir(&home)
            .and_then(|()| chmod(&home, 0o700))
            .inspect_err(|_| discard(&root))?;
        let dir = |name| root.join(name).display().to_string();
        let own = Workspace {
            src: dir("pack"),
            build: dir("output"),
            tmp: ws.tmp.clone(),
        };
        self.started
            .lock()
            .unwrap()
            .insert(step.name.clone(), started);
        Ok(own)
    }

    /// Every file that the attempt in the workspace `ws` found there, with its version.
    pub fn files(&self, ws: &Workspace) -> Vec<(PathBuf, FileVersion)> {
        let started = self.started.lock().unwrap();
        let own = |s: &&Started| s.root.join("pack") == Path::new(&ws.src);
        let Some(Started { root, tree, .. }) = started.values().find(own) else {
            return Vec::new();
        };
        let files = tree.iter().filter_map(|(path, entry)| match entry.kind {
            Kind::File { id, len, mtime, .. } => {
                Some((root.join(path), (id.0, id.1, len, mtime.0, mtime.1)))
            }
            _ => None,
        });
        files.collect()
    }

    /// The prerequisite that left `path`, relative to the pack, in the workspace `ws`.
    /// `None` if the pack has it so, or the attempt itself made it.
    #[cfg(unix)]
    pub fn left_by(&self, ws: &Workspace, path: &Path) -> Option<Arc<str>> {
        let started = self.started.lock().unwrap();
        let own = |s: &&Started| s.root.join("pack") == Path::new(&ws.src);
        let Started { root, left, .. } = started.values().find(own)?;
        let path = Path::new("pack").join(path);
        let (by, then) = left.get(&path)?;
        // What the attempt unpacked can have replaced it.
        let now = identity(&root.join(&path)).ok()?;
        (now == *then).then(|| by.clone())
    }

    /// Make the new workspace `root` and list what is in it.
    fn fill(
        &self,
        ws: &Workspace,
        step: &StepSpec,
        root: &Path,
        cancel: &Cancel,
    ) -> Result<Started> {
        let mut plan = Plan::default();
        plan.pack(Path::new(&ws.src), "pack")?;
        plan.pack(Path::new(&ws.build), "output")?;
        for name in &step.after {
            // An omitted or skipped prerequisite left no state.
            let Some(state) = self.finished.lock().unwrap().get(name).cloned() else {
                continue;
            };
            let changes = (*state)
                .as_ref()
                .map_err(|e| Error::other(format!("the state of {name}: {e}")))?;
            plan.replay(name, changes)?;
        }
        plan.write(root, cancel)?;
        let left = plan.left();
        let tree = scan(root, Access::Restored)
            .map_err(|e| e.of(|path| left.get(path).map(|by| &**by)))?;
        #[cfg(unix)]
        let left = {
            let mut known = BTreeMap::new();
            for (path, by) in left {
                if matches!(tree.get(&path), Some(e) if matches!(e.kind, Kind::File { .. })) {
                    continue;
                }
                // Below a directory that is closed to its owner there is no look.
                if let Ok(id) = identity(&root.join(&path)) {
                    known.insert(path, (by, id));
                }
            }
            known
        };
        Ok(Started {
            root: root.to_owned(),
            tree,
            #[cfg(unix)]
            left,
        })
    }

    /// The step has ended. Keep its changes if another step builds on them.
    pub fn settle(&self, step: &str, keep: bool) {
        let Some(Started {
            root, tree: before, ..
        }) = self.started.lock().unwrap().remove(step)
        else {
            return;
        };
        // A step that builds on this one gets a new home too.
        discard(&home(&root));
        if !keep {
            return discard(&root);
        }
        let changes = Changes::new(&root, before).map_err(|e| {
            discard(&root);
            e.to_string()
        });
        self.finished
            .lock()
            .unwrap()
            .insert(step.into(), Arc::new(changes));
    }
}

impl Changes {
    fn new(root: &Path, before: Tree) -> Result<Self> {
        let after = scan(root, Access::Opened).map_err(|e| e.of(|_| None))?;
        let removed = before
            .keys()
            .filter(|p| !after.contains_key(*p) && parent(&after, p) == Parent::Dir)
            .cloned()
            .collect();
        let written: Tree = after
            .into_iter()
            .filter(|(p, e)| before.get(p) != Some(e))
            .collect();
        // Each copy gets the listed mode, so opening the files here, once and
        // before any copy, gives every consumer the same state.
        for (path, entry) in &written {
            if matches!(entry.kind, Kind::File { .. }) && entry.mode & 0o400 == 0 {
                chmod(&root.join(path), entry.mode | 0o400)
                    .map_err(|e| Unfit::new(path, e).of(|_| None))?;
            }
        }
        let is_dir = |tree: &Tree, p| tree.get(p).is_some_and(|e: &Entry| e.kind == Kind::Dir);
        let found = written
            .keys()
            .filter(|p| is_dir(&written, *p) && is_dir(&before, *p))
            .cloned()
            .collect();
        Ok(Self {
            root: root.to_owned(),
            written,
            found,
            removed,
        })
    }
}

#[derive(PartialEq)]
enum Parent {
    Dir,
    Other,
    Missing,
}

/// What `tree` has above `path`: `Other` if any part of the way there is no
/// directory. The workspace itself is one.
fn parent(tree: &Tree, path: &Path) -> Parent {
    let mut found = Parent::Dir;
    for above in path.ancestors().skip(1) {
        match tree.get(above) {
            Some(e) if e.kind != Kind::Dir => return Parent::Other,
            None if !above.as_os_str().is_empty() => found = Parent::Missing,
            _ => {}
        }
    }
    found
}

/// The whole content of a new workspace, settled before any of it is written.
/// Every entry is below a directory of the plan, so writing it to an empty
/// place follows no link and removes nothing.
#[derive(Default)]
struct Plan {
    tree: Tree,
    /// Where each entry comes from, as an index of `sources`.
    from: BTreeMap<PathBuf, usize>,
    /// A directory, its place in the workspace, and the step that left it.
    sources: Vec<(PathBuf, &'static str, Option<Arc<str>>)>,
}

impl Plan {
    /// The unpacked files. They are only read: a retry checks them again.
    fn pack(&mut self, from: &Path, name: &'static str) -> Result<()> {
        #[cfg(windows)]
        let mode = 0o700;
        #[cfg(unix)]
        let mode = fs::metadata(from)
            .map_err(|e| Unfit::new(Path::new(name), e).of(|_| None))?
            .mode()
            & 0o7777;
        let kind = Kind::Dir;
        self.sources.push((from.to_owned(), name, None));
        self.put(PathBuf::from(name), Entry { kind, mode });
        let found = scan(from, Access::ReadOnly).map_err(|e| e.below(name).of(|_| None))?;
        for (path, entry) in found {
            self.put(Path::new(name).join(path), entry);
        }
        Ok(())
    }

    fn put(&mut self, path: PathBuf, entry: Entry) {
        self.from.insert(path.clone(), self.sources.len() - 1);
        self.tree.insert(path, entry);
    }

    fn remove(&mut self, path: &Path) {
        let below = self.tree.range(path.to_owned()..).map(|(p, _)| p);
        let below: Vec<_> = below.take_while(|p| p.starts_with(path)).cloned().collect();
        for path in below {
            self.tree.remove(&path);
            self.from.remove(&path);
        }
    }

    /// Apply what the step `name` changed. A later change of the same entry
    /// wins, but none reaches below what is no longer a directory.
    fn replay(&mut self, name: &str, changes: &Changes) -> Result<()> {
        let conflict = |path: &Path| {
            let path = path.display();
            Error::other(format!(
                "{name} changed {path} in a directory that another prerequisite replaced"
            ))
        };
        self.sources
            .push((changes.root.clone(), "", Some(name.into())));
        for path in &changes.removed {
            if parent(&self.tree, path) == Parent::Other {
                return Err(conflict(path));
            }
            self.remove(path);
        }
        for (path, entry) in &changes.written {
            let dir = entry.kind == Kind::Dir;
            // A step that only changed a directory's mode does not make it.
            let gone = changes.found.contains(path)
                && self.tree.get(path).is_none_or(|e| e.kind != Kind::Dir);
            if gone || parent(&self.tree, path) != Parent::Dir {
                return Err(conflict(path));
            }
            if !dir {
                self.remove(path);
            }
            self.put(path.clone(), entry.clone());
        }
        for (_, name, _) in &self.sources[..2] {
            let top = self.tree.get(Path::new(name));
            if top.is_some_and(|e| e.kind != Kind::Dir) {
                return Err(conflict(Path::new(name)));
            }
        }
        Ok(())
    }

    fn left(&self) -> Left {
        let by = |(path, index): (&PathBuf, &usize)| {
            Some((path.clone(), self.sources[*index].2.clone()?))
        };
        self.from.iter().filter_map(by).collect()
    }

    /// Write everything to `root`, which does not exist.
    fn write(&self, root: &Path, cancel: &Cancel) -> Result<()> {
        fs::create_dir(root)?;
        let mut dirs = Vec::new();
        let mut files = BTreeMap::new();
        for (path, entry) in &self.tree {
            if cancel.is_cancelled() {
                return Err(Error::other("stopped"));
            }
            let index = self.from[path];
            let (from, place, by) = &self.sources[index];
            let unfit = |e| Unfit::new(path, e).of(|_| by.as_deref());
            let dest = root.join(path);
            #[cfg(windows)]
            let _pin = hgl_ai_kit::windows::Directory::open(dest.parent().unwrap(), false)
                .map_err(unfit)?;
            match &entry.kind {
                Kind::Dir => {
                    fs::create_dir(&dest).map_err(unfit)?;
                    dirs.push((path, by, dest, entry.mode));
                }
                #[cfg(unix)]
                Kind::Link(target) => {
                    // A link to its own workspace keeps its place in this one.
                    let target = target
                        .strip_prefix(from)
                        .map_or_else(|_| target.clone(), |rel| root.join(place).join(rel));
                    std::os::unix::fs::symlink(target, &dest).map_err(unfit)?;
                }
                Kind::File { id, mtime, .. } => match files.entry((index, *id)) {
                    // Two names of one file stay so, within this workspace.
                    MapEntry::Occupied(first) => {
                        fs::hard_link(first.get(), &dest).map_err(unfit)?;
                    }
                    MapEntry::Vacant(new) => {
                        let source = from.join(path.strip_prefix(place).unwrap());
                        copy(&source, &dest, entry.mode, *mtime).map_err(unfit)?;
                        new.insert(dest);
                    }
                },
            }
        }
        // A directory its owner cannot write gets its mode after its entries.
        for (path, by, dir, mode) in dirs.iter().rev() {
            chmod(dir, *mode).map_err(|e| Unfit::new(path, e).of(|_| by.as_deref()))?;
        }
        Ok(())
    }
}

/// A path of a tree that could not be read or made, relative to the tree.
#[derive(Debug)]
struct Unfit {
    path: PathBuf,
    cause: Error,
}

impl Unfit {
    fn new(path: &Path, cause: Error) -> Self {
        let path = path.to_owned();
        Self { path, cause }
    }

    /// The same in the workspace, where the tree is at `place`.
    fn below(self, place: &str) -> Self {
        let place = Path::new(place);
        let path = match self.path.as_os_str().is_empty() {
            true => place.to_owned(),
            false => place.join(self.path),
        };
        Self { path, ..self }
    }

    /// The error, with the step that left the path, as `left` knows it. The path comes
    /// last: a long one is cut.
    fn of<'a>(self, left: impl FnOnce(&Path) -> Option<&'a str>) -> Error {
        let Self { path, cause } = self;
        let by = left(&path).map_or(String::new(), |by| format!(", left by the step {by}"));
        let name = match path.as_os_str().is_empty() {
            true => Path::new("."),
            false => &path,
        };
        Error::new(cause.kind(), format!("{cause}{by}: {}", name.display()))
    }
}

/// The `HOME` of the step whose workspace is `root`. See [`crate::exec::step_home`].
fn home(root: &Path) -> PathBuf {
    root.with_extension("home")
}

fn discard(root: &Path) {
    if let Err(e) = cleanup::task(root) {
        tracing::warn!(%e, root = %root.display(), "could not remove a step's directory");
    }
}

#[cfg(all(test, unix))]
thread_local! {
    /// Each path whose mode this thread set.
    static CHMODS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(windows)]
fn chmod(_: &Path, _: u32) -> Result<()> {
    Ok(())
}
#[cfg(unix)]
fn chmod(path: &Path, mode: u32) -> Result<()> {
    #[cfg(test)]
    CHMODS.with_borrow_mut(|set| set.push(path.to_owned()));
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// What a scan may do to a directory that is closed to its owner.
#[derive(Clone, Copy, PartialEq)]
enum Access {
    /// Nothing: others read the same files at the same time.
    ReadOnly,
    /// Open it, and close it again at the end.
    Restored,
    /// Open it for good.
    Opened,
}

/// Every directory, link and file below `root`, parents first.
#[cfg(windows)]
fn scan(root: &Path, _: Access) -> std::result::Result<Tree, Unfit> {
    use hgl_ai_kit::windows::Directory;
    let mut tree = Tree::new();
    let mut dirs = vec![PathBuf::new()];
    while let Some(dir) = dirs.pop() {
        let in_dir = |e| Unfit::new(&dir, e);
        let pin = Directory::open(&root.join(&dir), false).map_err(in_dir)?;
        for entry in fs::read_dir(pin.path()).map_err(in_dir)? {
            let entry = entry.map_err(in_dir)?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| Unfit::new(&dir.join(name), ErrorKind::InvalidInput.into()))?;
            let path = dir.join(&name);
            let unfit = |e| Unfit::new(&path, e);
            let kind = if entry.file_type().map_err(unfit)?.is_dir() {
                dirs.push(path.clone());
                Kind::Dir
            } else {
                let file = pin.read(&name).map_err(unfit)?;
                let (volume, index, len, time, _) =
                    super::windows::version(&file).map_err(unfit)?;
                use sha2::{Digest, Sha256};
                let mut digest = Sha256::new();
                std::io::copy(&mut &file, &mut digest).map_err(unfit)?;
                Kind::File {
                    digest: digest.finalize().into(),
                    id: (volume, index),
                    len,
                    mtime: (time, 0),
                    ctime: (0, 0),
                }
            };
            tree.insert(path, Entry { kind, mode: 0o700 });
        }
    }
    Ok(tree)
}

#[cfg(windows)]
fn copy(from: &Path, to: &Path, _: u32, _: (i64, i64)) -> Result<()> {
    let mut input = super::windows::read(from)?;
    let mut output = fs::File::create_new(to)?;
    std::io::copy(&mut input, &mut output)?;
    output.set_modified(input.metadata()?.modified()?)
}

#[cfg(unix)]
fn scan(root: &Path, access: Access) -> std::result::Result<Tree, Unfit> {
    let mut tree = Tree::new();
    let mut dirs = vec![PathBuf::new()];
    let mut opened = Vec::new();
    while let Some(dir) = dirs.pop() {
        let in_dir = |e| Unfit::new(&dir, e);
        for entry in fs::read_dir(root.join(&dir)).map_err(in_dir)? {
            let entry = entry.map_err(in_dir)?;
            let path = dir.join(entry.file_name());
            let unfit = |e| Unfit::new(&path, e);
            // This and `read_link` say what a link is, and follow none.
            let meta = entry.metadata().map_err(unfit)?;
            let mode = meta.mode() & 0o7777;
            let kind = if meta.is_dir() {
                if access != Access::ReadOnly && mode & 0o500 != 0o500 {
                    chmod(&entry.path(), mode | 0o500).map_err(unfit)?;
                    opened.push((path.clone(), mode));
                }
                dirs.push(path.clone());
                Kind::Dir
            } else if meta.is_symlink() {
                Kind::Link(fs::read_link(entry.path()).map_err(unfit)?)
            } else if meta.is_file() {
                Kind::File {
                    id: (meta.dev(), meta.ino()),
                    len: meta.len(),
                    mtime: (meta.mtime(), meta.mtime_nsec()),
                    ctime: (meta.ctime(), meta.ctime_nsec()),
                }
            } else {
                // A socket or pipe has no state without its process.
                continue;
            };
            tree.insert(path, Entry { kind, mode });
        }
    }
    if access == Access::Restored {
        for (dir, mode) in opened.iter().rev() {
            chmod(&root.join(dir), *mode).map_err(|e| Unfit::new(dir, e))?;
        }
    }
    Ok(tree)
}

/// The filesystem shares the bytes where it can.
#[cfg(unix)]
fn copy(from: &Path, to: &Path, mode: u32, (sec, nsec): (i64, i64)) -> Result<()> {
    use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
    // Two names of the plan can be one name to a filesystem that folds case.
    if to.symlink_metadata().is_ok() {
        return Err(ErrorKind::AlreadyExists.into());
    }
    fs::copy(from, to)?;
    chmod(to, mode)?;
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

#[cfg(all(test, unix))]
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
            self.try_attempt(index, name, after, &Cancel::default())
                .unwrap()
        }

        fn try_attempt(
            &self,
            index: usize,
            name: &str,
            after: &[&str],
            cancel: &Cancel,
        ) -> Result<Workspace> {
            let step = StepSpec {
                #[cfg(unix)]
                final_output_only: false,
                #[cfg(unix)]
                reuse: None,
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
                tools: vec![],
                mem_bytes: 0,
                time: std::time::Duration::ZERO,
                address_limit: false,
                pooled: false,
                sockets: false,
                terminal: false,
                sdks: vec![],
                resources: vec![],
                macos_debug: false,
            };
            self.states.attempt(&self.ws, &step, cancel)
        }

        /// The workspaces that are left, by the index of their step.
        fn left(&self) -> Vec<String> {
            let names = fs::read_dir(&self.ws.tmp).unwrap();
            let mut names: Vec<_> = names
                .filter_map(|e| {
                    Some(
                        e.unwrap()
                            .file_name()
                            .to_str()?
                            .strip_suffix(".run")?
                            .into(),
                    )
                })
                .collect();
            names.sort();
            names
        }
    }

    fn read(ws: &Workspace, name: &str) -> Option<String> {
        fs::read_to_string(Path::new(&ws.src).join(name)).ok()
    }

    #[test]
    fn retry_recreates_a_written_input_through_a_read_only_prerequisite() {
        use crate::{Recipe, build::Platform, driver, plan::resume::Resume};
        let recipe = Recipe::parse(
            "repo='fixture'\n[[step]]\nname='generate'\nrun='generate'\n\
             [[step]]\nname='check'\nrun='check'\nneeds=['generate']\n\
             [[step]]\nname='consume'\nrun='consume'\nneeds=['check']",
        )
        .unwrap();
        let generate = |run: &Run| {
            let ws = run.attempt(0, "generate", &[]);
            fs::write(Path::new(&ws.src).join("data/one"), "generated").unwrap();
            run.states.settle("generate", true);
        };
        let first = Run::new();
        assert!(!first.states.unchanged("generate"));
        generate(&first);
        let check = first.attempt(1, "check", &["generate"]);
        assert_eq!(read(&check, "data/one").as_deref(), Some("generated"));
        first.states.settle("check", true);
        assert!(!first.states.unchanged("generate"));
        assert!(first.states.unchanged("check"));
        let prior = Resume::from_run(&serde_json::json!({"id":"first","steps":[
            {"name":"generate","status":"pass","unchanged":first.states.unchanged("generate")},
            {"name":"check","status":"pass","unchanged":first.states.unchanged("check")},
            {"name":"consume","status":"not-run"}
        ]}))
        .unwrap();
        drop(first);
        let opts = driver::Options {
            resume: Some(prior),
            ..Default::default()
        };
        let plan = driver::plan(&recipe, Platform::Linux, &opts).unwrap();
        let retry = Run::new();
        assert!(!plan.rows[1].1.carried);
        if !plan.rows[0].1.carried {
            generate(&retry);
        }
        let recheck = retry.attempt(1, "check", &["generate"]);
        assert_eq!(read(&recheck, "data/one").as_deref(), Some("generated"));
        retry.states.settle("check", true);
        assert!(retry.states.unchanged("check"));
        let consumer = retry.attempt(2, "consume", &["generate", "check"]);
        assert_eq!(read(&consumer, "data/one").as_deref(), Some("generated"));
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
    fn no_change_is_replayed_through_a_link_of_another_prerequisite() {
        let run = Run::new();
        let outside = run.dir.path().join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::create_dir(Path::new(&run.ws.src).join("data/sub")).unwrap();
        fs::write(Path::new(&run.ws.src).join("data/sub/three"), "packed").unwrap();
        for name in ["one", "two", "sub/three"] {
            fs::write(outside.join(name), "outside").unwrap();
        }
        let a = run.attempt(0, "link", &[]);
        fs::remove_dir_all(Path::new(&a.src).join("data")).unwrap();
        symlink(&outside, Path::new(&a.src).join("data")).unwrap();
        run.states.settle("link", true);
        type Change = fn(&Path);
        let changes: [(&str, Change); 5] = [
            ("write", |data| fs::write(data.join("one"), "b").unwrap()),
            ("add", |data| fs::write(data.join("new"), "b").unwrap()),
            ("remove", |data| fs::remove_file(data.join("two")).unwrap()),
            ("remove-below", |data| {
                fs::remove_file(data.join("sub/three")).unwrap();
            }),
            ("chmod", |data| chmod(data, 0o711).unwrap()),
        ];
        for (index, (name, change)) in changes.into_iter().enumerate() {
            let b = run.attempt(index + 1, name, &[]);
            change(&Path::new(&b.src).join("data"));
            run.states.settle(name, true);
            let after = ["link", name];
            let e = run
                .try_attempt(9, "c", &after, &Cancel::default())
                .unwrap_err();
            assert!(e.to_string().contains(name), "{e}");
        }
        for name in ["one", "two", "sub/three"] {
            let kept = fs::read_to_string(outside.join(name)).unwrap();
            assert_eq!(kept, "outside");
        }
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 3);
        // Alone, or as the later change, the link itself is a valid state.
        for after in [&["link"][..], &["write", "link"]] {
            let c = run.attempt(9, "c", after);
            let data = Path::new(&c.src).join("data");
            assert_eq!(fs::read_link(data).unwrap(), outside);
        }
    }

    /// hgl-ai#7509: the next step gets each link as it is, wherever it leads.
    #[test]
    fn links_that_a_step_leaves_are_copied_and_their_step_is_known() {
        let run = Run::new();
        let outside = run.dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink("one", Path::new(&run.ws.src).join("data/packed")).unwrap();
        let links = [
            ("nothing", Path::new("none")),
            ("through", Path::new("one/none")),
            ("loop", Path::new("loop")),
            ("away", outside.as_path()),
        ];
        let a = run.attempt(0, "a", &[]);
        for (name, target) in links {
            symlink(target, Path::new(&a.src).join("data").join(name)).unwrap();
        }
        run.states.settle("a", true);
        let b = run.attempt(1, "b", &["a"]);
        let by = |name: &str| run.states.left_by(&b, &Path::new("data").join(name));
        for (name, target) in links {
            let link = Path::new(&b.src).join("data").join(name);
            assert_eq!(fs::read_link(&link).unwrap(), target);
            assert_eq!(by(name).as_deref(), Some("a"), "{name}");
        }
        assert_eq!(by("packed"), None);
        // A directory that is closed to its owner is restored, and its step is known.
        let shut = Path::new(&a.src).join("shut");
        let a = run.attempt(0, "a", &[]);
        assert_eq!(Path::new(&a.src).join("shut"), shut);
        fs::create_dir(&shut).unwrap();
        symlink("none", shut.join("link")).unwrap();
        chmod(&shut, 0).unwrap();
        run.states.settle("a", true);
        let c = run.attempt(2, "c", &["a"]);
        let shut = run.states.left_by(&c, Path::new("shut"));
        assert_eq!(shut.as_deref(), Some("a"));
        // This opens the directory, so that it can be removed.
        run.states.settle("c", false);
        // What the attempt puts in its place is its own, also with the same target.
        let away = Path::new(&b.src).join("data/away");
        fs::rename(&away, away.with_extension("old")).unwrap();
        symlink(&outside, &away).unwrap();
        assert_eq!(by("away"), None);
    }

    #[test]
    fn a_path_of_the_pack_is_named_with_its_place() {
        for (place, own) in [("pack", "pack"), ("output", "out")] {
            let run = Run::new();
            let dir = run.dir.path().join(own);
            fs::rename(&dir, run.dir.path().join("moved")).unwrap();
            fs::write(&dir, "").unwrap();
            let e = run.try_attempt(0, "a", &[], &Cancel::default());
            let e = e.unwrap_err().to_string();
            assert!(e.ends_with(&format!(": {place}")), "{e}");
        }
        let below = |path: &str| {
            let e = Unfit::new(Path::new(path), ErrorKind::NotFound.into());
            e.below("output").path
        };
        assert_eq!(below("a/b"), Path::new("output/a/b"));
        assert_eq!(below("").as_os_str(), "output");
    }

    #[test]
    fn a_path_that_cannot_be_prepared_is_named_with_its_step() {
        let run = Run::new();
        let a = run.attempt(0, "a", &[]);
        let made = Path::new(&a.src).join("made");
        fs::write(&made, "a").unwrap();
        run.states.settle("a", true);
        fs::remove_file(&made).unwrap();
        let e = run
            .try_attempt(1, "b", &["a"], &Cancel::default())
            .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound);
        let e = e.to_string();
        assert!(e.ends_with(", left by the step a: pack/made"), "{e}");
        assert_eq!(run.left(), ["s0"]);
    }

    #[test]
    fn the_unpacked_files_are_only_read() {
        let run = Run::new();
        let data = Path::new(&run.ws.src).join("data");
        // Its owner can list this one and not enter it. Empty, it needs no more.
        let shut = Path::new(&run.ws.src).join("shut");
        fs::create_dir(&shut).unwrap();
        let modes = [(&data, 0o555), (&shut, 0o600)];
        for (dir, mode) in modes {
            chmod(dir, mode).unwrap();
        }
        for index in [0, 1] {
            CHMODS.take();
            let ws = run.attempt(index, "a", &[]);
            let set = CHMODS.take();
            // The copy got its mode, so the record would show a change of the pack too.
            assert!(set.contains(&Path::new(&ws.src).join("shut")));
            let packed = |p: &&PathBuf| p.starts_with(&run.ws.src) || p.starts_with(&run.ws.build);
            assert_eq!(set.iter().find(packed), None);
            for (dir, mode) in modes {
                let copy = Path::new(&ws.src).join(dir.file_name().unwrap());
                for dir in [dir, &copy] {
                    assert_eq!(dir.metadata().unwrap().mode() & 0o777, mode);
                }
            }
            // A directory without write permission keeps its files from the fixture's end.
            run.states.settle("a", false);
            assert!(run.left().is_empty());
        }
        for (dir, _) in modes {
            chmod(dir, 0o700).unwrap();
        }
    }

    #[test]
    fn a_removed_directory_is_gone_for_a_dependent() {
        let run = Run::new();
        let a = run.attempt(0, "a", &[]);
        fs::remove_dir_all(Path::new(&a.src).join("data")).unwrap();
        run.states.settle("a", true);
        let b = run.attempt(1, "b", &["a"]);
        assert!(!Path::new(&b.src).join("data").exists());
        fs::create_dir(Path::new(&b.src).join("data")).unwrap();
        fs::write(Path::new(&b.src).join("data/three"), "b").unwrap();
        run.states.settle("b", true);
        let c = run.attempt(2, "c", &["a", "b"]);
        assert!(read(&c, "data/one").is_none());
        assert_eq!(read(&c, "data/three").unwrap(), "b");
    }

    #[test]
    fn every_consumer_gets_the_recorded_modes_and_hard_links() {
        let run = Run::new();
        let a = run.attempt(0, "a", &[]);
        let made = Path::new(&a.src).join("made");
        fs::write(&made, "a").unwrap();
        fs::hard_link(&made, Path::new(&a.src).join("same")).unwrap();
        chmod(&made, 0).unwrap();
        run.states.settle("a", true);
        for index in [1, 2, 2] {
            let b = run.attempt(index, "b", &["a"]);
            let made = Path::new(&b.src).join("made").metadata().unwrap();
            assert_eq!(made.mode() & 0o7777, 0);
            let same = Path::new(&b.src).join("same");
            assert_eq!(same.metadata().unwrap().ino(), made.ino());
            // Two names within this attempt, and none of another one's.
            assert_eq!(made.nlink(), 2);
            chmod(&same, 0o600).unwrap();
            fs::write(&same, "b").unwrap();
            assert_eq!(read(&b, "made").unwrap(), "b");
        }
    }

    #[test]
    fn no_failed_or_stopped_setup_leaves_a_workspace() {
        let run = Run::new();
        let stopped = Cancel::default();
        stopped.cancel();
        run.try_attempt(0, "a", &[], &stopped).unwrap_err();
        assert!(run.left().is_empty());
        // A finished step whose workspace cannot be listed.
        run.attempt(0, "a", &[]);
        assert_eq!(run.left(), ["s0"]);
        let root = Path::new(&run.ws.tmp).join("s0.run");
        fs::rename(&root, run.dir.path().join("moved")).unwrap();
        fs::write(&root, "").unwrap();
        run.states.settle("a", true);
        assert!(run.left().is_empty());
        run.try_attempt(1, "b", &["a"], &Cancel::default())
            .unwrap_err();
        assert!(run.left().is_empty());
    }

    #[test]
    fn each_attempt_has_an_empty_home_of_its_own_that_goes_with_it() {
        let run = Run::new();
        let home = |index| {
            let scratch = crate::exec::step_tmp(&run.ws.tmp, index);
            PathBuf::from(crate::exec::step_home(&scratch))
        };
        let empty = |index| {
            assert_eq!(home(index).metadata().unwrap().mode() & 0o777, 0o700);
            assert_eq!(fs::read_dir(home(index)).unwrap().count(), 0);
        };
        run.attempt(0, "a", &[]);
        run.attempt(1, "b", &[]);
        assert_ne!(home(0), home(1));
        empty(0);
        // Closed to its owner, as a module cache can be.
        fs::create_dir(home(0).join("cache")).unwrap();
        fs::write(home(0).join("cache/file"), "a").unwrap();
        chmod(&home(0).join("cache"), 0o500).unwrap();
        empty(1);
        // A retry, and then a step that builds on this one.
        run.attempt(0, "a", &[]);
        empty(0);
        fs::write(home(0).join("file"), "a").unwrap();
        run.states.settle("a", true);
        assert!(!home(0).exists());
        run.attempt(2, "c", &["a"]);
        empty(2);
        for name in ["b", "c"] {
            run.states.settle(name, false);
        }
        assert!(!home(1).exists() && !home(2).exists());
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
