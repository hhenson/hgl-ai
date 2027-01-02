//! Lane-local C++ candidates. Only the supervisor owns the index, even
//! while a step has read access to the contents of a seed.
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, renameat, statat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Cancel, Local, Workspace, artifact_directory};
use crate::cache::at;
use crate::exec::local::{remove_dir, tree};
use crate::lock::FileLock;

#[cfg(target_os = "macos")]
mod macos;
pub(in crate::exec::local) mod rust;

const INDEX_LIMIT: u64 = 16 << 20;

/// Take a lock of the store, or fail at once when another has it. The build holds its place
/// here, and a seed or a candidate is optional: it goes on without one.
fn lock(path: &Path) -> io::Result<FileLock> {
    FileLock::try_lock(path)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "the cache store is in use"))
}

pub struct CxxStore {
    root: PathBuf,
    /// In tree's work root, where a link in place of its directories is not followed.
    beside: bool,
    repo: String,
    limit: u64,
    pub(crate) seed: Option<Seed>,
}

pub(crate) struct Seed {
    pub path: PathBuf,
    pub commit: String,
    _reader: FileLock,
}

// Oldest first. A record becomes visible only after its cache is sealed.
// Keep mutable metadata and the reader lock outside the payload.
#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    repo: String,
    tree: String,
    bytes: u64,
    main: Option<String>,
}

struct Index {
    _guard: FileLock,
    records: Vec<Record>,
    collection_blocked: bool,
}

impl Local {
    pub(in crate::exec::local) fn open_store(
        &self,
        ws: &Workspace,
        repo: &str,
        url: &str,
        cancel: &Cancel,
    ) -> Option<CxxStore> {
        if self.cxx_cache_bytes == 0 || ws.job.is_none() {
            return None;
        }
        self.fetch_dir()?;
        let mut store = self.store_for(ws, repo);
        match self.choose(&store, repo, url, cancel) {
            Ok(seed) => store.seed = seed,
            Err(error) => tracing::warn!(%error, "building without a C++ seed"),
        }
        Some(store)
    }

    /// The seed of `store` that main's history proves.
    fn choose(
        &self,
        store: &CxxStore,
        repo: &str,
        url: &str,
        cancel: &Cancel,
    ) -> io::Result<Option<Seed>> {
        // The mirror belongs to this generation. Only supervisors write
        // the store, so a takeover can keep it across generations.
        let fetch = self
            .fetch_dir()
            .ok_or_else(|| io::Error::other("this lane fetches no history"))?;
        let mirror = fetch.join(format!("cxx-{:x}.git", Sha256::digest(repo)));
        let mut held = None;
        store.pages(|from| {
            if held.is_none() {
                held = Some(self.fetch_history(&mirror, url, cancel)?);
            }
            self.history_page(&mirror, from, cancel)
        })
    }

    /// The store lies beside the checkouts, in tree's work root: a rename moves a build's
    /// cache in, and none crosses a mount. The lane's root can be a mount of its own, also
    /// one of the same disk (hgl-ai#6257).
    pub(super) fn store_for(&self, ws: &Workspace, repo: &str) -> CxxStore {
        let former = CxxStore::new(&self.root, repo, self.cxx_cache_bytes);
        let Some(work) = tree::work_root(Path::new(&ws.src)) else {
            return former;
        };
        let store = CxxStore {
            beside: true,
            ..CxxStore::new(&work.join(".builder"), repo, self.cxx_cache_bytes)
        };
        let now = store.directory().and_then(|dir| dir.metadata());
        if let Err(error) = now.and_then(|now| former.retire(&now)) {
            tracing::warn!(%error, "did not clear the former C++ cache store");
        }
        store
    }

    // Neither the checkout nor its refs are evidence of landing. Keep this
    // bare mirror outside the step grants, using only the lane's transport.
    fn fetch_history(&self, mirror: &Path, url: &str, cancel: &Cancel) -> io::Result<FileLock> {
        let held = lock(&mirror.with_extension("lock"))?;
        fs::create_dir_all(mirror)?;
        let query = |args: &[&str]| {
            let cmd = self.git_command(mirror, args);
            self.launcher
                .start("git", &[mirror], &[])?
                .capture_small_git(&cmd, 16 << 20, cancel)
        };
        if !mirror.join("HEAD").exists() {
            query(&["init", "--quiet", "--bare", "--template="])?;
        }
        let fetch = self.git_command(
            mirror,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
                url,
                "+refs/heads/main:refs/heads/input",
            ],
        );
        let (run, _) = self.launcher.start("git", &[mirror], &[])?.fetch_git(
            &fetch,
            Duration::from_secs(120),
            cancel,
        );
        if run.stopped || run.exit != Some(0) || run.limit.is_some() || run.error.is_some() {
            return Err(io::Error::other("C++ seed main fetch failed"));
        }
        Ok(held)
    }

    #[cfg(test)]
    fn main_history(&self, mirror: &Path, url: &str, cancel: &Cancel) -> io::Result<String> {
        let _held = self.fetch_history(mirror, url, cancel)?;
        self.history_page(mirror, "refs/heads/input", cancel)
    }

    fn history_page(&self, mirror: &Path, from: &str, cancel: &Cancel) -> io::Result<String> {
        let rows = self
            .operating
            .read()
            .cxx_history_rows
            .unwrap_or(self.cxx_history_rows);
        let cmd = self.git_command(
            mirror,
            &[
                "--no-replace-objects",
                "log",
                "--first-parent",
                "--no-show-signature",
                "--format=%H %T",
                &format!("--max-count={rows}"),
                if from == "refs/heads/input" {
                    "--skip=0"
                } else {
                    "--skip=1"
                },
                from,
                "--",
            ],
        );
        self.launcher
            .start("git", &[mirror], &[])?
            .capture_small_git(&cmd, INDEX_LIMIT, cancel)
    }
}

impl CxxStore {
    pub(crate) fn new(parent: &Path, repo: &str, limit: u64) -> Self {
        Self {
            root: parent.join("cxx-store"),
            beside: false,
            repo: repo.into(),
            limit,
            seed: None,
        }
    }

    fn entry(&self, id: &str) -> PathBuf {
        self.root.join(format!("entry-{id}"))
    }

    /// The store's directory, made where there is none.
    fn directory(&self) -> io::Result<File> {
        if !self.beside {
            fs::create_dir_all(&self.root)?;
            if !self.root.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("invalid C++ cache root"));
            }
            return File::open(&self.root);
        }
        let own = |path: &Path| {
            if let Err(e) = fs::create_dir(path)
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e);
            }
            let dir = at::open_pinned(path).map_err(|e| {
                io::Error::other(format!("no cache store without following a link: {e}"))
            })?;
            let dir = File::from(dir);
            // SAFETY: geteuid has no preconditions.
            if dir.metadata()?.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::other("the cache store is another user's"));
            }
            Ok(dir)
        };
        own(self.root.parent().unwrap_or(&self.root))?;
        own(&self.root)
    }

    fn index(&self) -> io::Result<Index> {
        self.directory()?;
        let guard = lock(&self.root.join("store.lock"))?;
        let mut records: Vec<Record> = match File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root.join("index"))
        {
            Ok(file) => {
                let meta = file.metadata()?;
                if !meta.is_file() {
                    return Err(io::Error::other("invalid C++ cache index"));
                }
                // Supervisors may run different versions during handover.
                // Rebuild an incompatible index, but preserve real I/O errors.
                if meta.len() > INDEX_LIMIT {
                    Vec::new()
                } else {
                    let input = io::BufReader::new(file.take(INDEX_LIMIT));
                    match serde_json::from_reader(input) {
                        Ok(records) => records,
                        Err(e) if e.is_io() => return Err(e.into()),
                        Err(_) => Vec::new(),
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e),
        };
        // Only accept generated names before using an id as a path component.
        if records
            .iter()
            .any(|r| !crate::container::valid_nonce(&r.id))
        {
            records.clear();
        }
        // Recover interrupted moves and evictions, including numeric names
        // from older versions. An incompatible index loses the sizes of
        // pinned entries. Also count an undeletable entry as consuming the
        // entire budget: no second quarantine until the first is reclaimed.
        let live: HashSet<_> = records.iter().map(|r| r.id.as_str()).collect();
        let mut collection_blocked = false;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("entry-"))
                && entry.file_type()?.is_dir()
                && !live.contains(id)
            {
                if let Some(_exclusive) = FileLock::try_lock(&entry.path().join("reader"))? {
                    collection_blocked |= !discard_unindexed(&entry.path());
                } else {
                    collection_blocked = true;
                }
            }
        }
        Ok(Index {
            _guard: guard,
            records,
            collection_blocked,
        })
    }

    fn save(&self, records: &mut Vec<Record>) -> io::Result<()> {
        // Prefer all unpromoted candidates to a current seed. If a reduced
        // budget cannot fit the seeds either, drop only idle ones.
        let mut evicted = Vec::new();
        records.retain(|r| {
            self.entry(&r.id)
                .join("cache")
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir())
        });
        let mut bytes: u128 = records.iter().map(|r| u128::from(r.bytes)).sum();
        for promoted in [false, true] {
            for record in records.iter_mut().filter(|r| r.main.is_some() == promoted) {
                if bytes <= u128::from(self.limit) {
                    break;
                }
                let path = self.entry(&record.id);
                if let Some(exclusive) = FileLock::try_lock(&path.join("reader"))? {
                    evicted.push((path, exclusive));
                    bytes -= u128::from(record.bytes);
                    record.bytes = 0;
                }
            }
        }
        records.retain(|r| r.bytes != 0);
        let tmp = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(&tmp, records)?;
        if tmp.as_file().metadata()?.len() > INDEX_LIMIT {
            return Err(io::Error::other("C++ cache index too large"));
        }
        tmp.persist(self.root.join("index"))?;
        // The index is written. What stays of an eviction is for the sweep in `index`.
        for (path, _exclusive) in evicted {
            discard_unindexed(&path);
        }
        Ok(())
    }

    /// Remove every entry that no build reads, here where the store was before. `now` is the
    /// store in use. Two paths can lead to one directory, by a link or a bind mount, so the
    /// directories are compared and not the paths.
    fn retire(mut self, now: &fs::Metadata) -> io::Result<()> {
        let here = match fs::metadata(&self.root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            here => here?,
        };
        if (here.dev(), here.ino()) == (now.dev(), now.ino()) {
            return Ok(());
        }
        self.limit = 0;
        let mut index = self.index()?;
        self.save(&mut index.records)
    }

    // Never hold store.lock over a fetch. Keep just the first match and
    // the evidence that the previous seed is its ancestor. select checks
    // both again under the lock, including any intervening promotion.
    fn pages(&self, mut read: impl FnMut(&str) -> io::Result<String>) -> io::Result<Option<Seed>> {
        let records = self.index()?.records;
        let mut here = records.iter().filter(|r| r.repo == self.repo);
        let trees: HashSet<_> = here.clone().map(|r| r.tree.as_str()).collect();
        if trees.is_empty() {
            return Ok(None);
        }
        let current = here.find_map(|r| r.main.as_deref());
        let mut from = String::from("refs/heads/input");
        let mut proof = String::new();
        loop {
            let page = read(&from)?;
            if page.is_empty() {
                return Ok(None);
            }
            for line in page.lines() {
                let Some((commit, tree)) = line.split_once(' ') else {
                    return Ok(None);
                };
                if crate::check_head(commit).is_err()
                    || crate::check_head(tree).is_err()
                    || commit == from
                {
                    return Ok(None);
                }
                from.clear();
                from.push_str(commit);
                if proof.is_empty() && trees.contains(tree) {
                    proof.push_str(line);
                    if current.is_none() {
                        return self.select(&proof);
                    }
                }
                if current == Some(commit) {
                    if !proof.is_empty() {
                        proof.push('\n');
                    }
                    proof.push_str(line);
                    return self.select(&proof);
                }
            }
        }
    }

    pub(crate) fn select(&self, history: &str) -> io::Result<Option<Seed>> {
        let Index {
            _guard,
            mut records,
            ..
        } = self.index()?;
        // A concurrent fetch may already have advanced the seed past this
        // snapshot. Never roll back, even if its commit is absent here.
        let current = records
            .iter()
            .position(|r| r.repo == self.repo && r.main.is_some());
        let mut chosen = None;
        let mut found_current = false;
        for line in history.lines() {
            let Some((commit, tree)) = line.split_once(' ') else {
                return Ok(None);
            };
            if crate::check_head(commit).is_err() || crate::check_head(tree).is_err() {
                return Ok(None);
            }
            if chosen.is_none()
                && let Some(i) = records
                    .iter()
                    .rposition(|r| r.repo == self.repo && r.tree == tree)
            {
                chosen = Some((i, commit));
                if current.is_none() {
                    break;
                }
            }
            if let Some(i) = current
                && records[i].main.as_deref() == Some(commit)
            {
                if records[i].tree != tree {
                    return Ok(None);
                }
                chosen.get_or_insert((i, commit));
                found_current = true;
                break;
            }
        }
        if let Some(i) = current {
            if !found_current {
                return Ok(None);
            }
            records[i].main = None;
        }
        let selected = chosen.map(|(i, commit)| {
            records[i].main = Some(commit.into());
            records[i].id.clone()
        });
        self.save(&mut records)?;
        let Some(record) = selected.and_then(|id| records.iter().find(|r| r.id == id)) else {
            return Ok(None);
        };
        let path = self.entry(&record.id);
        let cache = path.join("cache");
        if !cache.symlink_metadata()?.permissions().readonly() {
            return Ok(None);
        }
        Ok(Some(Seed {
            path: cache.canonicalize()?,
            commit: record.main.clone().unwrap(),
            _reader: FileLock::shared(&path.join("reader"))?,
        }))
    }

    /// Take the build's cache as a candidate. `Some` says why the store kept none.
    pub(crate) fn publish(
        mut self,
        ws: &Workspace,
        tree: &str,
        tracked_profiles: bool,
    ) -> io::Result<Option<&'static str>> {
        self.seed.take();
        let build = artifact_directory(ws, Path::new(&ws.build))?;
        let mut index = self.index()?;
        if index.collection_blocked {
            tracing::warn!(
                repo = %self.repo,
                "skipping C++ cache candidate: collection blocked by unindexed entry"
            );
            return Ok(Some("collection blocked by unindexed entry"));
        }
        // A surviving macOS descendant can retain a pathname grant after
        // the reader lock is gone. Never derive a new path from index state.
        let id = crate::exec::launch::new_nonce()?;
        let path = self.entry(&id);
        fs::create_dir(&path)?;
        let moved = || -> io::Result<u64> {
            let dir = File::open(&path)?;
            // A successful tracked step has drained its profile. Session
            // cleanup alone cannot rule out a retained writable descriptor.
            let snapshot = cfg!(target_os = "macos") && !tracked_profiles;
            let source = if snapshot { "input" } else { "cache" };
            #[cfg(test)]
            tests::same_mount(Path::new(&ws.build), &path)?;
            renameat(&build, "ccache", &dir, source)?;
            let cache = openat(
                &dir,
                source,
                OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            let target = snapshot
                .then(|| new_directory(&dir, c"cache"))
                .transpose()?;
            let bytes = seal(File::from(cache), target, 0)?;
            if snapshot {
                discard(&path.join(source))?;
            }
            Ok(bytes)
        };
        let bytes = match moved() {
            Ok(bytes) if bytes <= self.limit => bytes,
            Ok(bytes) => {
                discard_unindexed(&path);
                return Err(io::Error::other(format!(
                    "C++ cache ({bytes} bytes) exceeds store limit ({} bytes)",
                    self.limit
                )));
            }
            Err(error) => {
                discard_unindexed(&path);
                return Err(error);
            }
        };
        index.records.push(Record {
            id: id.clone(),
            repo: self.repo.clone(),
            tree: tree.into(),
            bytes,
            main: None,
        });
        self.save(&mut index.records)?;
        if index.records.iter().any(|r| r.id == id) {
            tracing::info!(
                repo = %self.repo,
                %tree,
                bytes,
                "published C++ cache candidate"
            );
            Ok(None)
        } else {
            let reason = "C++ cache evicted on publication";
            tracing::warn!(
                repo = %self.repo,
                %tree,
                bytes,
                reason,
                "skipping C++ cache candidate"
            );
            Ok(Some(reason))
        }
    }
}

// macOS can refuse removal of a mode-000 subtree. Leave any remainder
// unindexed for the next sweep. Returning it to the job would prevent
// workspace cleanup from releasing the slot.
fn discard_unindexed(path: &Path) -> bool {
    if let Err(error) = discard(path) {
        #[cfg(target_os = "macos")]
        if let Ok(parent) = File::open(path)
            && macos::prepare_cleanup(&parent, c".").is_ok()
            && discard(path).is_ok()
        {
            return true;
        }
        tracing::warn!(%error, "could not remove abandoned C++ cache");
        return false;
    }
    true
}

fn discard(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    tests::removable(path)?;
    remove_dir(path).map_err(|e| io::Error::other(format!("{e:?}")))
}

// Walk the quarantined directory by descriptor. Do not follow links,
// chmod a hard-linked file outside the cache, or open a special file.
fn seal(dir: File, target: Option<File>, depth: usize) -> io::Result<u64> {
    if depth > 32 {
        return Err(io::Error::other("excessive cache depth"));
    }
    if target.is_none() {
        dir.set_permissions(fs::Permissions::from_mode(0o500))?;
    }
    let mut bytes = 4096u64;
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let stat = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let size = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child = openat(&dir, name, flags | OFlags::DIRECTORY, Mode::empty())?;
                let output = target
                    .as_ref()
                    .map(|to| new_directory(to, name))
                    .transpose()?;
                seal(File::from(child), output, depth + 1)?
            }
            FileType::RegularFile => {
                let file = File::from(openat(&dir, name, flags, Mode::empty())?);
                let meta = file.metadata()?;
                if !meta.is_file() || meta.nlink() != 1 {
                    return Err(io::Error::other("linked C++ cache file"));
                }
                #[cfg(target_os = "macos")]
                let (file, meta) = if let Some(to) = &target {
                    let copy = macos::snapshot(&file, to, name)?;
                    let meta = copy.metadata()?;
                    (copy, meta)
                } else {
                    (file, meta)
                };
                if name == c"stats" {
                    // The pinned ccache 4.14.4 stores cleanups_performed as
                    // counter 30 in each shard. A cleanup can evict earlier
                    // hits. Refuse that cache instead of publishing a subset.
                    let mut counters = String::new();
                    (&file).take(4096).read_to_string(&mut counters)?;
                    if counters.lines().nth(29) != Some("0") {
                        return Err(io::Error::other("incomplete C++ cache after cleanup"));
                    }
                }
                file.set_permissions(fs::Permissions::from_mode(0o400))?;
                meta.len().max(4096)
            }
            _ => return Err(io::Error::other("unexpected C++ cache entry")),
        };
        bytes = bytes.saturating_add(size);
    }
    if let Some(output) = target {
        output.set_permissions(fs::Permissions::from_mode(0o500))?;
    }
    Ok(bytes)
}

fn new_directory(parent: &File, name: &std::ffi::CStr) -> io::Result<File> {
    rustix::fs::mkdirat(parent, name, Mode::RWXU)?;
    Ok(File::from(openat(
        parent,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

#[cfg(test)]
pub(super) mod tests;
