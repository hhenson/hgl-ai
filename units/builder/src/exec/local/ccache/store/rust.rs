//! A trial (hgl-ai#8244): the first build of a task's place starts from the build folder of
//! the last passing main. A build takes a clone and owns it, so no step reads the store.
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::time::{Instant, SystemTime};

use super::*;
use crate::exec::Executor as _;

/// The sources as the saved build had them, beside its `cache`.
const SOURCES: &str = "sources";
/// What the builder itself stages or takes away for each build.
const OWN: [&str; 3] = ["cargo-home", "ccache", "hgl-ai-sources"];
/// Each group of a recipe has its own two below `groups`.
const OUTPUTS: [&str; 3] = ["target", "intermediates", "groups"];
/// A clone on its way into the build folder.
const INCOMING: &str = ".rust-seed";
const DEPTH: usize = 64;

/// What a build with this trial holds: the sources that it began with, and what it says.
pub struct RustSeed {
    store: CxxStore,
    sources: BTreeMap<String, Source>,
    pub(crate) note: Option<String>,
}

/// A tracked file, or a directory of them. `id` is Git's mode and blob, or the digest of a
/// directory's tracked names.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Source {
    id: String,
    size: u64,
    modified: SystemTime,
}

/// Makes the second file a clone of the first.
type CloneFile = fn(&File, &File) -> io::Result<()>;

/// The blocks are shared or it fails: a store of whole copies would fill the disk.
fn share(from: &File, to: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::io::Errno;
        let shared = match rustix::fs::ioctl_ficlone(to, from) {
            // ZFS can refuse blocks that are not on disk yet.
            Err(Errno::AGAIN) => {
                from.sync_all()?;
                rustix::fs::ioctl_ficlone(to, from)
            }
            shared => shared,
        };
        shared.map_err(|e| match e {
            Errno::OPNOTSUPP | Errno::INVAL | Errno::XDEV | Errno::NOTTY => {
                io::Error::other(format!("the file system does not clone files ({e})"))
            }
            e => e.into(),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (from, to);
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Local {
    /// Begin a build with this trial: `gib` is the room of the repository's store, and zero
    /// clears it. `None` where the build takes no part.
    pub(in crate::exec::local) fn begin_rust_seed(
        &self,
        ws: &Workspace,
        repo: &str,
        url: Option<&str>,
        gib: u32,
        cancel: &Cancel,
    ) -> Option<RustSeed> {
        // Another build can read the sources of a shared checkout, whose times change here.
        let job = Path::new(ws.job.as_deref()?);
        if Path::new(&ws.build) != job.join("build") {
            return None;
        }
        let work = tree::work_root(Path::new(&ws.src))?;
        let store = CxxStore::for_rust(&work, repo, u64::from(gib) << 30);
        if gib == 0 {
            if let Err(error) = store.clear() {
                tracing::warn!(%error, repo, "did not clear the store of Rust seeds");
            }
            return None;
        }
        let mut seed = RustSeed {
            store,
            sources: BTreeMap::new(),
            note: None,
        };
        let first = !OUTPUTS
            .iter()
            .any(|name| Path::new(&ws.build).join(name).symlink_metadata().is_ok());
        let begun = (|| {
            if !self.private_mounts(ws)? {
                // Cargo's fingerprints hold the paths of the packages.
                return Err(io::Error::other("this host has no private job mounts"));
            }
            let mut sources = self.tracked_sources(ws)?;
            let src = Path::new(&ws.src);
            let mut note = None;
            if first {
                let url = url.ok_or_else(|| io::Error::other("no Git URL of the repository"))?;
                note = Some(match self.choose(&seed.store, repo, url, cancel)? {
                    Some(from) => from.fill(ws, &sources, share, cancel)?,
                    None => "no Rust seed: none of a landed main yet".into(),
                });
            }
            measure(src, &mut sources);
            Ok((sources, note))
        })();
        match begun {
            Ok((sources, note)) => (seed.sources, seed.note) = (sources, note),
            Err(error) => {
                tracing::warn!(%error, repo, "building without a Rust seed");
                seed.note = Some(format!("no Rust seed: {error}"));
            }
        }
        Some(seed)
    }

    #[cfg(target_os = "linux")]
    fn private_mounts(&self, ws: &Workspace) -> io::Result<bool> {
        Ok(crate::exec::mounts::Mounts::for_job(ws, self)?.private())
    }

    #[cfg(not(target_os = "linux"))]
    fn private_mounts(&self, _: &Workspace) -> io::Result<bool> {
        Ok(false)
    }

    /// The index of the checkout, before a step can change it.
    fn tracked_sources(&self, ws: &Workspace) -> io::Result<BTreeMap<String, Source>> {
        let list = |args: &[&str]| self.git(&ws.src, args).ok().filter(|out| out.ok);
        // An older Git lists no submodules this way. Their files then count as changed.
        let out = list(&["ls-files", "--stage", "-z", "--recurse-submodules"])
            .or_else(|| list(&["ls-files", "--stage", "-z"]))
            .ok_or_else(|| io::Error::other("Git did not list the checkout"))?;
        Ok(listed(&out.stdout))
    }
}

/// The files of `git ls-files --stage -z` and the directories that hold them.
fn listed(text: &str) -> BTreeMap<String, Source> {
    let source = |id| Source {
        id,
        size: 0,
        modified: SystemTime::UNIX_EPOCH,
    };
    let mut all = BTreeMap::new();
    let mut names: BTreeMap<&str, std::collections::BTreeSet<String>> = BTreeMap::new();
    for row in text.split('\0') {
        let Some((id, path)) = row.split_once('\t') else {
            continue;
        };
        // A name that is not UTF-8 came changed.
        if path.contains('\u{fffd}') {
            continue;
        }
        all.insert(path.to_owned(), source(id.to_owned()));
        let mut below = path;
        loop {
            let (dir, name) = below.rsplit_once('/').unwrap_or(("", below));
            // A name that is there already has its parents too.
            if !names.entry(dir).or_default().insert(name.to_owned()) || dir.is_empty() {
                break;
            }
            below = dir;
        }
    }
    for (dir, names) in names {
        let names: Vec<_> = names.into_iter().collect();
        let id = hex::encode(Sha256::digest(names.join("\0")));
        all.insert(dir.to_owned(), source(id));
    }
    all
}

/// Note the size and the time of each source. One that cannot be read is left out.
fn measure(src: &Path, sources: &mut BTreeMap<String, Source>) {
    sources.retain(|path, source| match stat(src, path) {
        Some((size, modified)) => {
            (source.size, source.modified) = (size, modified);
            true
        }
        None => false,
    });
}

/// A directory's size says nothing of its names.
fn stat(src: &Path, path: &str) -> Option<(u64, SystemTime)> {
    let meta = src.join(path).symlink_metadata().ok()?;
    let size = if meta.is_dir() { 0 } else { meta.len() };
    Some((size, meta.modified().ok()?))
}

impl Seed {
    /// Clone this seed into the empty build folder, and give each source that is the same as
    /// then the time that it had then: Cargo and Ninja compare times. The answer says what
    /// was taken.
    fn fill(
        &self,
        ws: &Workspace,
        sources: &BTreeMap<String, Source>,
        copy: CloneFile,
        cancel: &Cancel,
    ) -> io::Result<String> {
        let started = Instant::now();
        let entry = self.path.parent().unwrap_or(&self.path);
        let saved = io::BufReader::new(File::open(entry.join(SOURCES))?.take(INDEX_LIMIT));
        let saved: BTreeMap<String, Source> = serde_json::from_reader(saved)?;
        let build = Path::new(&ws.build);
        let incoming = build.join(INCOMING);
        let mut moved = Vec::new();
        let filled = (|| {
            fs::create_dir(&incoming)?;
            let mut tree = CloneTree::new(copy, u64::MAX, cancel);
            tree.clone_into(&File::open(&self.path)?, &File::open(&incoming)?, 0)?;
            for from in fs::read_dir(&incoming)? {
                let from = from?;
                let to = build.join(from.file_name());
                if to.symlink_metadata().is_err() {
                    fs::rename(from.path(), &to)?;
                    moved.push(to);
                }
            }
            Ok::<_, io::Error>(tree.bytes)
        })();
        // A part of a seed is no folder of a passing build.
        if filled.is_err() {
            for path in &moved {
                discard(path)?;
            }
        }
        if incoming.symlink_metadata().is_ok() {
            discard(&incoming)?;
        }
        let bytes = filled?;
        let src = Path::new(&ws.src);
        let mut same = 0;
        for (path, now) in sources {
            if let Some(then) = saved.get(path).filter(|then| then.id == now.id)
                && set_modified(&src.join(path), then.modified).is_ok()
            {
                same += 1;
            }
        }
        let note = format!(
            "Rust seed of main {}: {} MiB, {same} of {} sources the same, {} ms",
            &self.commit[..12],
            bytes >> 20,
            sources.len(),
            started.elapsed().as_millis(),
        );
        tracing::info!("{note}");
        Ok(note)
    }
}

/// The time of a symbolic link stays: nothing opens one here.
fn set_modified(path: &Path, modified: SystemTime) -> io::Result<()> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?
        .set_modified(modified)
}

impl CxxStore {
    /// Each repository has its own store, as each has its own room.
    fn for_rust(work: &Path, repo: &str, limit: u64) -> Self {
        let name = hex::encode(&Sha256::digest(repo)[..8]);
        Self {
            root: work.join(".builder").join(format!("rust-store-{name}")),
            beside: true,
            repo: repo.into(),
            limit,
            seed: None,
        }
    }

    /// Remove every entry that no build reads.
    fn clear(&self) -> io::Result<()> {
        if self.root.symlink_metadata().is_err() {
            return Ok(());
        }
        let mut index = self.index()?;
        self.save(&mut index.records)
    }
}

impl RustSeed {
    /// Save a clone of the passing build's folder as a candidate. `Some` says why there is
    /// none. The steps of the build have ended.
    pub(crate) fn publish(
        self,
        ws: &Workspace,
        tree: &str,
        cancel: &Cancel,
    ) -> io::Result<Option<&'static str>> {
        self.publish_with(ws, tree, share, cancel)
    }

    fn publish_with(
        mut self,
        ws: &Workspace,
        tree: &str,
        copy: CloneFile,
        cancel: &Cancel,
    ) -> io::Result<Option<&'static str>> {
        if self.sources.is_empty() {
            // The build has said at its start why it has no part in this.
            return Ok(None);
        }
        let started = Instant::now();
        let src = Path::new(&ws.src);
        // One that a step wrote has another time, and counts as changed for the next build.
        self.sources
            .retain(|path, was| stat(src, path) == Some((was.size, was.modified)));
        let store = &self.store;
        let (path, id, _held) = {
            let index = store.index()?;
            if index.records.iter().any(|r| r.tree == tree) {
                return Ok(None);
            }
            if index.collection_blocked {
                return Ok(Some("another candidate is on its way or cannot be removed"));
            }
            let id = crate::exec::launch::new_nonce()?;
            let path = store.entry(&id);
            fs::create_dir(&path)?;
            // Without this hold the next look at the store takes the entry for a left one.
            let held = lock(&path.join("reader"))?;
            (path, id, held)
        };
        let saved = (|| {
            let cache = path.join("cache");
            fs::create_dir(&cache)?;
            let mut clone = CloneTree::new(copy, store.limit, cancel);
            clone.clone_into(&File::open(&ws.build)?, &File::open(&cache)?, 0)?;
            let sources = serde_json::to_vec(&self.sources)?;
            if sources.len() as u64 > INDEX_LIMIT {
                return Err(io::Error::other("too many sources"));
            }
            fs::write(path.join(SOURCES), sources)?;
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o500))?;
            let mut index = store.index()?;
            index.records.push(Record {
                id: id.clone(),
                repo: store.repo.clone(),
                tree: tree.into(),
                bytes: clone.bytes.max(1),
                main: None,
            });
            store.save(&mut index.records)?;
            Ok(clone.bytes)
        })();
        match saved {
            Ok(bytes) => {
                tracing::info!(
                    repo = %store.repo,
                    %tree,
                    bytes,
                    ms = started.elapsed().as_millis() as u64,
                    "published a Rust seed candidate"
                );
                Ok(None)
            }
            Err(error) => {
                discard_unindexed(&path);
                Err(error)
            }
        }
    }
}

struct CloneTree<'a> {
    copy: CloneFile,
    limit: u64,
    /// The sizes of the files, which is more than their clones take.
    bytes: u64,
    /// The files with more than one name, by inode, so that they count once.
    linked: HashSet<u64>,
    cancel: &'a Cancel,
}

impl<'a> CloneTree<'a> {
    fn new(copy: CloneFile, limit: u64, cancel: &'a Cancel) -> Self {
        Self {
            copy,
            limit,
            bytes: 0,
            linked: HashSet::new(),
            cancel,
        }
    }

    /// Steps wrote `from`. Walk it by descriptor, follow no link and open no special file.
    /// The modes and times stay, as Cargo and Ninja compare them.
    fn clone_into(&mut self, from: &File, to: &File, depth: usize) -> io::Result<()> {
        if depth > DEPTH {
            return Err(io::Error::other("the build folder is too deep"));
        }
        let profile = is_profile(from);
        for entry in Dir::read_from(from)? {
            if self.cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let entry = entry?;
            let name = entry.file_name();
            if name == c"." || name == c".." || (depth == 0 && left_out(name)) {
                continue;
            }
            // The state of incremental compiling would be most of the store.
            if profile && name == c"incremental" {
                continue;
            }
            let stat = statat(from, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => {
                    let child = openat(from, name, flags | OFlags::DIRECTORY, Mode::empty())?;
                    let child = File::from(child);
                    let output = new_directory(to, name)?;
                    self.clone_into(&child, &output, depth + 1)?;
                    finish(&child.metadata()?, &output)?;
                }
                FileType::RegularFile => {
                    let file = File::from(openat(from, name, flags, Mode::empty())?);
                    let meta = file.metadata()?;
                    if !meta.is_file() {
                        return Err(io::Error::other("a file changed during the clone"));
                    }
                    if meta.nlink() == 1 || self.linked.insert(meta.ino()) {
                        self.bytes = self.bytes.saturating_add(meta.len().max(4096));
                    }
                    if self.bytes > self.limit {
                        return Err(io::Error::other(format!(
                            "the build folder exceeds the room of {} GiB",
                            self.limit >> 30
                        )));
                    }
                    let new = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
                    let output = File::from(openat(to, name, new, Mode::RUSR | Mode::WUSR)?);
                    if meta.len() > 0 {
                        (self.copy)(&file, &output)?;
                    }
                    finish(&meta, &output)?;
                }
                FileType::Symlink => {
                    let target = rustix::fs::readlinkat(from, name, Vec::new())?;
                    rustix::fs::symlinkat(&target, to, name)?;
                }
                // A test's socket or pipe is of no use to another build.
                _ => {}
            }
        }
        Ok(())
    }
}

fn left_out(name: &CStr) -> bool {
    // A cold build of the task has its folder here, by its ID.
    name.to_str().is_ok_and(|name| {
        OWN.contains(&name) || name == INCOMING || crate::build::check_build_id(name).is_ok()
    })
}

/// Whether Cargo keeps the output of one profile here, by its lock.
fn is_profile(dir: &File) -> bool {
    [c".cargo-lock", c".cargo-build-lock"]
        .iter()
        .any(|lock| statat(dir, *lock, AtFlags::SYMLINK_NOFOLLOW).is_ok())
}

fn finish(from: &fs::Metadata, to: &File) -> io::Result<()> {
    to.set_permissions(fs::Permissions::from_mode(from.mode() & 0o777))?;
    to.set_modified(from.modified()?)
}

/// What the state of incremental compiling takes on disk in the Cargo outputs of `build`.
pub(in crate::exec::local) fn incremental_bytes(build: &Path) -> u64 {
    fn walk(dir: &Path, counts: bool, depth: usize) -> u64 {
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        let profile = !counts && File::open(dir).is_ok_and(|dir| is_profile(&dir));
        let mut bytes = 0;
        for entry in entries.flatten() {
            // Of the entry itself: no link is followed.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let state = counts || (profile && entry.file_name() == "incremental");
            if state {
                bytes += meta.blocks() * 512;
            }
            // `groups/NAME/intermediates/TRIPLE/PROFILE` is the deepest profile.
            let below = state || (!profile && depth < 5);
            if meta.is_dir() && below && depth < DEPTH {
                bytes += walk(&entry.path(), state, depth + 1);
            }
        }
        bytes
    }
    OUTPUTS
        .iter()
        .map(|name| walk(&build.join(name), false, 1))
        .sum()
}

#[cfg(test)]
mod tests;
