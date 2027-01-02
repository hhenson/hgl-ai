//! A trial (hgl-ai#8244): the first build of a task's place starts from the build folder of
//! the last passing main. A build takes a clone and owns it, so no step reads the store.
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::time::{Instant, SystemTime};

use super::*;
use crate::exec::{BuildRoots, Executor as _};

/// The sources as the saved build had them, beside its `cache`.
const SOURCES: &str = "sources";
/// What the builder itself stages or takes away for each build.
const OWN: [&str; 3] = ["cargo-home", "ccache", "hgl-ai-sources"];
/// Each group of a recipe has its own two below `groups`.
const OUTPUTS: [&str; 3] = ["target", "intermediates", "groups"];
/// A clone on its way into the build folder.
const INCOMING: &str = ".rust-seed";
const DEPTH: usize = 64;
/// In [`Source::bytes`], where no digest is needed.
const DIRECTORY: &str = "directory";
/// The most links on the way to a source, as Linux has it.
const LINKS: usize = 40;
/// The most bytes of sources that are compared, as for a source that is unpacked.
const SOURCE_BYTES: u64 = crate::exec::source::LIMITS.bytes;

/// What a build with this trial holds: the sources that it began with, and what it says.
pub struct RustSeed {
    store: CxxStore,
    sources: BTreeMap<String, Source>,
    pub(crate) note: Option<String>,
}

impl std::fmt::Debug for RustSeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustSeed")
            .field("note", &self.note)
            .finish()
    }
}

/// A tracked file, or a directory of them. `id` is Git's mode and blob, or the digest of a
/// directory's tracked names.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Source {
    id: String,
    size: u64,
    modified: SystemTime,
    /// The digest of a file in the checkout or of where a link leads, or [`DIRECTORY`]. Empty
    /// where it is not what the index says or cannot be read, for a link that leads to no
    /// tracked file, and in a seed from before this was noted.
    #[serde(default)]
    bytes: String,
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
    /// clears it. `None` where the build takes no part. No other build may read the sources
    /// yet, as their times change here. An error: a part of a seed is left in the folder.
    pub(in crate::exec::local) fn begin_rust_seed(
        &self,
        ws: &Workspace,
        repo: &str,
        url: Option<&str>,
        gib: u32,
        cancel: &Cancel,
    ) -> io::Result<Option<RustSeed>> {
        // A reader of a shared checkout has its own folder, and never changes the sources.
        let Some(job) = ws.job.as_deref().map(Path::new) else {
            return Ok(None);
        };
        let build = Path::new(&ws.build);
        if build != job.join("build") {
            return Ok(None);
        }
        let Some(work) = tree::work_root(Path::new(&ws.src)) else {
            return Ok(None);
        };
        let roots = self.build_roots();
        let store = CxxStore::for_rust(&work, repo, roots.as_ref(), u64::from(gib) << 30);
        if gib == 0 {
            if let Err(error) = store.clear() {
                tracing::warn!(%error, repo, "did not clear the store of Rust seeds");
            }
            return Ok(None);
        }
        let mut seed = RustSeed {
            store,
            sources: BTreeMap::new(),
            note: None,
        };
        // A folder that cannot be read is no reason to stop: nothing of a seed is in it.
        let probe = is_fresh(build);
        let first = matches!(probe, Ok(true));
        let begun = (|| {
            probe?;
            if !self.private_mounts(ws)? {
                // Cargo's fingerprints hold the paths of the packages.
                return Err(io::Error::other("this host has no private job mounts"));
            }
            let mut sources = self.tracked_sources(ws)?;
            read_bytes(Path::new(&ws.src), &mut sources, SOURCE_BYTES, cancel)?;
            let mut note = None;
            if first {
                let url = url.ok_or_else(|| io::Error::other("no Git URL of the repository"))?;
                note = Some(match self.choose(&seed.store, repo, url, cancel)? {
                    Some(from) => from.fill(ws, &sources, share, SystemTime::now(), cancel)?,
                    None => "no Rust seed: none of a landed main yet".into(),
                });
            }
            measure(Path::new(&ws.src), &mut sources)?;
            Ok((sources, note))
        })();
        match begun {
            Ok((sources, note)) => (seed.sources, seed.note) = (sources, note),
            Err(error) => {
                if first && !is_fresh(build)? {
                    return Err(error);
                }
                tracing::warn!(%error, repo, "building without a Rust seed");
                seed.note = Some(format!("no Rust seed: {error}"));
            }
        }
        Ok(Some(seed))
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
        // Without the submodules an old file of one would pass for an unchanged one.
        let args = ["ls-files", "--stage", "-z", "--recurse-submodules"];
        let out = self.git(&ws.src, &args).ok().filter(|out| out.ok);
        let out = out.ok_or_else(|| io::Error::other("Git did not list the checkout"))?;
        let sources = listed(&out.stdout)?;
        for (path, _) in sources.iter().filter(|(_, s)| s.id.starts_with("160000 ")) {
            if fs::read_dir(Path::new(&ws.src).join(path))?
                .next()
                .is_some()
            {
                return Err(io::Error::other(format!("Git did not list {path}")));
            }
        }
        Ok(sources)
    }
}

/// The files of `git ls-files --stage -z` and the directories that hold them.
fn listed(text: &str) -> io::Result<BTreeMap<String, Source>> {
    let source = |id| Source {
        id,
        size: 0,
        modified: SystemTime::UNIX_EPOCH,
        bytes: String::new(),
    };
    let mut all = BTreeMap::new();
    let mut names: BTreeMap<&str, std::collections::BTreeSet<String>> = BTreeMap::new();
    for row in text.split('\0') {
        let Some((id, path)) = row.split_once('\t') else {
            continue;
        };
        // A name that is not UTF-8 came changed, so its file cannot be found.
        if path.contains('\u{fffd}') {
            return Err(io::Error::other("a tracked name is not UTF-8"));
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
    Ok(all)
}

/// Whether nothing of a build is in the folder yet.
fn is_fresh(build: &Path) -> io::Result<bool> {
    let entries = at::list(&at::open_pinned(build)?)?;
    Ok(entries.iter().all(|(name, _)| left_out(name)))
}

/// Note the size and the time of each source, after its bytes are read.
fn measure(src: &Path, sources: &mut BTreeMap<String, Source>) -> io::Result<()> {
    let mut checkout = Checkout::open(src)?;
    for (path, source) in sources.iter_mut() {
        match checkout.stat(path) {
            Some((size, modified)) => (source.size, source.modified) = (size, modified),
            None => source.bytes.clear(),
        }
    }
    Ok(())
}

/// A checkout that an earlier build may have written: each entry is reached by descriptor from
/// its root, and no link on the way or in its place is followed.
struct Checkout {
    root: OwnedFd,
    /// The files of a directory follow each other, so the last one stays open.
    last: Option<(PathBuf, OwnedFd)>,
}

impl Checkout {
    fn open(src: &Path) -> io::Result<Self> {
        let root = at::open_pinned(src)?;
        Ok(Self { root, last: None })
    }

    /// The directory that holds `path`, and the name there. The root is its own `.`.
    fn entry(&mut self, path: &str) -> io::Result<(&OwnedFd, CString)> {
        let path = Path::new(path);
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok((&self.root, c".".to_owned()));
        };
        let name = CString::new(name.as_bytes())?;
        let last = match self.last.take() {
            Some(last) if last.0 == parent => last,
            _ => (parent.to_owned(), at::open_dir(&self.root, parent)?),
        };
        Ok((&self.last.insert(last).1, name))
    }

    /// A directory's size says nothing of its names.
    fn stat(&mut self, path: &str) -> Option<(u64, SystemTime)> {
        let (dir, name) = self.entry(path).ok()?;
        let stat = statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        let size = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => 0,
            _ => stat.st_size as u64,
        };
        let secs = u64::try_from(stat.st_mtime).ok()?;
        let since = Duration::new(secs, stat.st_mtime_nsec as u32);
        Some((size, SystemTime::UNIX_EPOCH + since))
    }

    /// Of the entry itself, also where it is a link.
    fn set_modified(&mut self, path: &str, modified: SystemTime) -> io::Result<()> {
        use rustix::fs::{Timespec, Timestamps, UTIME_OMIT, utimensat};
        let since = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let times = Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
            last_modification: Timespec {
                tv_sec: since.as_secs() as _,
                tv_nsec: since.subsec_nanos() as _,
            },
        };
        let (dir, name) = self.entry(path)?;
        Ok(utimensat(dir, &name, &times, AtFlags::SYMLINK_NOFOLLOW)?)
    }
}

/// What the index says that a source is, by Git's mode. A directory of files has none.
fn kind(source: &Source) -> FileType {
    match source.id.split_once(' ') {
        Some(("120000", _)) => FileType::Symlink,
        Some(("160000", _)) | None => FileType::Directory,
        Some(_) => FileType::RegularFile,
    }
}

/// Note in `bytes` what the checkout holds: Git's filters make the bytes of a file, so they can
/// differ while the blob does not (hgl-ai#8509). `most` bounds the bytes of all files.
fn read_bytes(
    src: &Path,
    sources: &mut BTreeMap<String, Source>,
    most: u64,
    cancel: &Cancel,
) -> io::Result<()> {
    let mut checkout = Checkout::open(src)?;
    let mut left = most;
    let mut buffer = vec![0; 1 << 16];
    let mut links = BTreeMap::new();
    for (path, source) in sources.iter_mut() {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        source.bytes.clear();
        let Ok((dir, name)) = checkout.entry(path) else {
            continue;
        };
        match kind(source) {
            FileType::Symlink => {
                // It fails for anything else.
                if let Ok(target) = rustix::fs::readlinkat(dir, &name, Vec::new()) {
                    source.bytes = hex::encode(Sha256::digest(target.to_bytes()));
                    links.insert(path.clone(), target);
                }
                continue;
            }
            FileType::Directory => {
                let found = statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW);
                if found.is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::Directory) {
                    source.bytes = DIRECTORY.into();
                }
                continue;
            }
            _ => {}
        }
        let Some(mut file) = at::open_file(dir, &name) else {
            continue;
        };
        let mut digest = Sha256::new();
        loop {
            if cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };
            left = (left.checked_sub(n as u64))
                .ok_or_else(|| io::Error::other("the sources are too large to compare"))?;
            digest.update(&buffer[..n]);
        }
        source.bytes = hex::encode(digest.finalize());
    }
    // Nothing compares what another one leads to.
    let stray = |link: &&String| !leads_to_source(link, &links, sources);
    let stray: Vec<_> = links.keys().filter(stray).cloned().collect();
    for link in stray {
        if let Some(source) = sources.get_mut(&link) {
            source.bytes.clear();
        }
    }
    Ok(())
}

/// Whether `link` leads to a tracked file of the checkout, over tracked entries alone. A
/// directory can hold files that nothing compares. `links` has the target of each link.
fn leads_to_source(
    link: &str,
    links: &BTreeMap<String, CString>,
    sources: &BTreeMap<String, Source>,
) -> bool {
    let (dir, name) = link.rsplit_once('/').unwrap_or(("", link));
    let mut here: Vec<&str> = dir.split('/').filter(|name| !name.is_empty()).collect();
    let mut ahead = vec![name];
    let mut followed = 0;
    let mut found = FileType::Directory;
    while let Some(name) = ahead.pop() {
        // Also before `..` and after the last slash.
        if found != FileType::Directory {
            return false;
        }
        match name {
            "" | "." => continue,
            ".." => {
                if here.pop().is_none() {
                    return false;
                }
                continue;
            }
            name => here.push(name),
        }
        let path = here.join("/");
        let Some(source) = sources.get(&path).filter(|s| !s.bytes.is_empty()) else {
            return false;
        };
        found = kind(source);
        if found == FileType::Symlink {
            followed += 1;
            // A tracked name is UTF-8.
            let target = links.get(&path).and_then(|target| target.to_str().ok());
            let Some(target) = target.filter(|t| followed <= LINKS && !t.starts_with('/')) else {
                return false;
            };
            here.pop();
            found = FileType::Directory;
            ahead.extend(target.split('/').rev());
        }
    }
    found == FileType::RegularFile
}

/// Whether the checkout holds the source `now` as the saved build had it `then`.
fn unchanged(then: &Source, now: &Source) -> bool {
    // A seed from before `bytes` says nothing of a file or a link. For a directory the index
    // is enough.
    let same = match then.bytes.is_empty() {
        true => kind(now) == FileType::Directory,
        false => then.bytes == now.bytes,
    };
    then.id == now.id && !now.bytes.is_empty() && same
}

impl Seed {
    /// Clone this seed into the fresh build folder. Each source that is the same as then gets
    /// the time that it had then, and each other one `now`: Cargo and Ninja compare times, and
    /// a checkout that is used again can hold an old change. A seed with an output that is not
    /// older, as after a correction of the clock, would hide a change and is not taken. The
    /// answer says what was taken. After an error the folder is as it was, or not fresh.
    fn fill(
        &self,
        ws: &Workspace,
        sources: &BTreeMap<String, Source>,
        copy: CloneFile,
        now: SystemTime,
        cancel: &Cancel,
    ) -> io::Result<String> {
        let started = Instant::now();
        let entry = self.path.parent().unwrap_or(&self.path);
        let saved = io::BufReader::new(File::open(entry.join(SOURCES))?.take(INDEX_LIMIT));
        let saved: BTreeMap<String, Source> = serde_json::from_reader(saved)?;
        let mut checkout = Checkout::open(Path::new(&ws.src))?;
        let (same, changed): (Vec<_>, Vec<_>) = sources
            .iter()
            .partition(|(path, now)| saved.get(*path).is_some_and(|then| unchanged(then, now)));
        // Cargo looks at the time of the file that a link leads to.
        if let Some((path, _)) = changed.iter().find(|(_, s)| s.id.starts_with("120000 ")) {
            let why = format!("the link {path} changed or leads to no tracked file");
            return Err(io::Error::other(why));
        }
        let build = Path::new(&ws.build);
        let incoming = build.join(INCOMING);
        if incoming.symlink_metadata().is_ok() {
            discard(&incoming)?;
        }
        let filled = (|| {
            fs::create_dir(&incoming)?;
            let from = at::open_pinned(&self.path)?;
            let to = File::from(at::open_pinned(&incoming)?);
            let mut tree = CloneTree::new(copy, u64::MAX, cancel);
            tree.clone_into(&from, &to, 0)?;
            let late = || io::Error::other("the seed has an output that is not older than now");
            // Also with no change yet: the next edit of the task gets such a time.
            if now <= tree.newest {
                return Err(late());
            }
            for (path, _) in &changed {
                checkout.set_modified(path, now)?;
                // The file system can keep a coarser time.
                if checkout
                    .stat(path)
                    .is_none_or(|(_, kept)| kept <= tree.newest)
                {
                    return Err(late());
                }
            }
            install(ws, &incoming)?;
            Ok::<_, io::Error>(tree.bytes)
        })();
        if let Err(error) = discard(&incoming) {
            tracing::warn!(%error, "did not clear the way of a Rust seed");
        }
        let bytes = filled?;
        // One that keeps its time is compiled again, and no more.
        let same = same
            .iter()
            .filter(|(path, _)| {
                let then = saved[*path].modified;
                checkout.set_modified(path, then).is_ok()
            })
            .count();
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

/// Move what is in `incoming` into the build folder, all of it or nothing.
fn install(ws: &Workspace, incoming: &Path) -> io::Result<()> {
    let build = Path::new(&ws.build);
    let names: Vec<_> = at::list(&at::open_pinned(incoming)?)?
        .into_iter()
        .map(|(name, _)| OsStr::from_bytes(name.to_bytes()).to_owned())
        .collect();
    let here = at::open_pinned(build)?;
    if let Some(name) = names.iter().find(|name| at::exists(&here, Path::new(name))) {
        return Err(io::Error::other(format!(
            "the build folder has {} already",
            name.display()
        )));
    }
    // A builder that ends in between leaves a folder that the next build takes for stale.
    if let Some(job) = &ws.job {
        BuildRoots::forget(Path::new(job))?;
    }
    for (moved, name) in names.iter().enumerate() {
        if let Err(error) = fs::rename(incoming.join(name), build.join(name)) {
            for name in &names[..moved] {
                if let Err(error) = discard(&build.join(name)) {
                    tracing::warn!(%error, "a part of a Rust seed stays");
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

impl CxxStore {
    /// Each repository has its own store, as each has its own room. An output can name the
    /// builder's own directories, so a seed is only for the same ones.
    fn for_rust(work: &Path, repo: &str, roots: Option<&BuildRoots>, limit: u64) -> Self {
        let name = hex::encode(&Sha256::digest(repo)[..8]);
        Self {
            root: work.join(".builder").join(format!("rust-store-{name}")),
            beside: true,
            repo: match roots {
                Some(roots) => format!("{repo} {} {}", roots.root, roots.generation),
                None => repo.into(),
            },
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
    /// It takes nothing and saves nothing.
    #[cfg(test)]
    pub(crate) fn idle() -> Self {
        Self {
            store: CxxStore::for_rust(Path::new(""), "demo", None, 0),
            sources: BTreeMap::new(),
            note: None,
        }
    }

    /// Save a clone of the passing build's folder as a candidate. `Some` says why there is
    /// none. The steps of the build have ended.
    pub(crate) fn publish(
        &self,
        ws: &Workspace,
        tree: &str,
        cancel: &Cancel,
    ) -> io::Result<Option<&'static str>> {
        self.publish_with(ws, tree, share, cancel)
    }

    fn publish_with(
        &self,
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
        let mut checkout = Checkout::open(Path::new(&ws.src))?;
        // One that a step wrote has another time, and counts as changed for the next build.
        let sources: BTreeMap<_, _> = self
            .sources
            .iter()
            .filter(|(path, was)| {
                !was.bytes.is_empty() && checkout.stat(path) == Some((was.size, was.modified))
            })
            .collect();
        let sources = serde_json::to_vec(&sources)?;
        if sources.len() as u64 > INDEX_LIMIT {
            return Err(io::Error::other("too many sources"));
        }
        let store = &self.store;
        let (path, id, held) = {
            let mut index = store.index()?;
            if index.records.iter().any(|r| r.repo != store.repo) {
                // Of roots that are gone. The next look removes what no build reads.
                index.records.retain(|r| r.repo == store.repo);
                store.save(&mut index.records)?;
                drop(index);
                index = store.index()?;
            }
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
            clone.charge(sources.len() as u64)?;
            let to = File::from(at::open_pinned(&cache)?);
            clone.clone_into(&at::open_pinned(Path::new(&ws.build))?, &to, 0)?;
            fs::write(path.join(SOURCES), &sources)?;
            fs::set_permissions(&cache, fs::Permissions::from_mode(0o500))?;
            let mut index = store.index()?;
            index.records.push(Record {
                id: id.clone(),
                repo: store.repo.clone(),
                tree: tree.into(),
                bytes: clone.bytes,
                main: None,
            });
            // The lock of the store protects it now. With the hold, a store with room for one
            // would give up the seed of main for a candidate that may never land.
            drop(held);
            store.save(&mut index.records)?;
            let kept = index.records.iter().any(|r| r.id == id);
            Ok((clone.bytes, kept))
        })();
        match saved {
            Ok((bytes, true)) => {
                tracing::info!(
                    repo = %store.repo,
                    %tree,
                    bytes,
                    ms = started.elapsed().as_millis() as u64,
                    "published a Rust seed candidate"
                );
                Ok(None)
            }
            Ok((_, false)) => Ok(Some("no room beside the seed of main")),
            Err(error) => {
                discard_unindexed(&path);
                Err(error)
            }
        }
    }
}

const ENTRY: u64 = 4096;

struct CloneTree<'a> {
    copy: CloneFile,
    limit: u64,
    /// The sizes of the files, which is more than their clones take, and [`ENTRY`] at least
    /// for everything that has an inode.
    bytes: u64,
    /// The time of the newest file.
    newest: SystemTime,
    /// The files with more than one name, so that their blocks count once.
    linked: HashSet<(u64, u64)>,
    cancel: &'a Cancel,
}

impl<'a> CloneTree<'a> {
    fn new(copy: CloneFile, limit: u64, cancel: &'a Cancel) -> Self {
        Self {
            copy,
            limit,
            bytes: 0,
            newest: SystemTime::UNIX_EPOCH,
            linked: HashSet::new(),
            cancel,
        }
    }

    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        self.bytes = self.bytes.saturating_add(bytes.max(ENTRY));
        if self.bytes > self.limit {
            return Err(io::Error::other(format!(
                "the build folder exceeds the room of {} GiB",
                self.limit >> 30
            )));
        }
        Ok(())
    }

    /// Steps wrote `from`, so it is walked by descriptor and no link is followed. The modes
    /// and times stay, as Cargo and Ninja compare them.
    fn clone_into(&mut self, from: &OwnedFd, to: &File, depth: usize) -> io::Result<()> {
        if depth > DEPTH {
            return Err(io::Error::other("the build folder is too deep"));
        }
        let profile = is_profile(from);
        for (name, kind) in at::list(from)? {
            if self.cancel.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let name = name.as_c_str();
            // The state of incremental compiling would be most of the store.
            if (depth == 0 && left_out(name)) || (profile && name == c"incremental") {
                continue;
            }
            match kind {
                FileType::Directory => {
                    self.charge(0)?;
                    let child = at::open_dir(from, plain(name))?;
                    let output = new_directory(to, name)?;
                    self.clone_into(&child, &output, depth + 1)?;
                    finish(&File::from(child).metadata()?, &output)?;
                }
                FileType::RegularFile => {
                    let file = at::open_file(from, name).ok_or_else(|| {
                        io::Error::other(format!("cannot read {}", plain(name).display()))
                    })?;
                    let meta = file.metadata()?;
                    self.newest = self.newest.max(meta.modified()?);
                    let again = meta.nlink() > 1 && !self.linked.insert((meta.dev(), meta.ino()));
                    self.charge(if again { 0 } else { meta.len() })?;
                    let new = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
                    let output = File::from(openat(to, name, new, Mode::RUSR | Mode::WUSR)?);
                    if meta.len() > 0 {
                        (self.copy)(&file, &output)?;
                    }
                    finish(&meta, &output)?;
                }
                FileType::Symlink => {
                    self.charge(0)?;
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

fn plain(name: &CStr) -> &Path {
    Path::new(OsStr::from_bytes(name.to_bytes()))
}

fn left_out(name: &CStr) -> bool {
    // A cold build of the task has its folder here, by its ID.
    name.to_str().is_ok_and(|name| {
        OWN.contains(&name) || name == INCOMING || crate::build::check_build_id(name).is_ok()
    })
}

/// Whether Cargo keeps the output of one profile here, by its lock.
fn is_profile(dir: &OwnedFd) -> bool {
    [".cargo-lock", ".cargo-build-lock"]
        .iter()
        .any(|lock| at::exists(dir, Path::new(lock)))
}

fn finish(from: &fs::Metadata, to: &File) -> io::Result<()> {
    to.set_permissions(fs::Permissions::from_mode(from.mode() & 0o777))?;
    to.set_modified(from.modified()?)
}

/// What the state of incremental compiling takes on disk in the Cargo outputs of `build`.
/// Steps wrote them: no link is followed, and a file with more names counts once.
pub(in crate::exec::local) fn incremental_bytes(build: &Path) -> io::Result<u64> {
    incremental_sum(build, |stat| stat.st_blocks as u64 * 512)
}

fn incremental_sum(build: &Path, size: fn(&rustix::fs::Stat) -> u64) -> io::Result<u64> {
    fn walk(
        dir: &OwnedFd,
        size: fn(&rustix::fs::Stat) -> u64,
        counts: bool,
        depth: usize,
        seen: &mut HashSet<(u64, u64)>,
    ) -> io::Result<u64> {
        if depth > DEPTH {
            return Err(io::Error::other("the build folder is too deep"));
        }
        let profile = !counts && is_profile(dir);
        let mut bytes = 0;
        for (name, kind) in at::list(dir)? {
            let name = name.as_c_str();
            let state = counts || (profile && name == c"incremental");
            if state {
                let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
                if stat.st_nlink == 1
                    || kind == FileType::Directory
                    || seen.insert((stat.st_dev as u64, stat.st_ino as u64))
                {
                    bytes += size(&stat);
                }
            }
            // `groups/NAME/intermediates/TRIPLE/PROFILE` is the deepest profile.
            let below = state || (!profile && depth < 5);
            if kind == FileType::Directory && below {
                bytes += walk(
                    &at::open_dir(dir, plain(name))?,
                    size,
                    state,
                    depth + 1,
                    seen,
                )?;
            }
        }
        Ok(bytes)
    }
    let build = at::open_pinned(build)?;
    let mut seen = HashSet::new();
    let mut bytes = 0;
    for (name, kind) in at::list(&build)? {
        let output = OUTPUTS
            .iter()
            .any(|output| name.to_bytes() == output.as_bytes());
        if output && kind == FileType::Directory {
            bytes += walk(
                &at::open_dir(&build, plain(&name))?,
                size,
                false,
                1,
                &mut seen,
            )?;
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests;
