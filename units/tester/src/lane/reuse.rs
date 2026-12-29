//! Persistent copies are private to Tester. Cap only sees scratch.
use super::cleanup;
use crate::{exec::Cancel, lock::FileLock};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Error, ErrorKind, Result},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime},
};

pub(crate) const VAR: &str = "HGL_AI_REUSE_DIR";

#[derive(Clone, Debug)]
pub(crate) struct Store {
    root: PathBuf,
    repo: String,
    publish: bool,
    age: Duration,
}

pub(crate) struct View {
    store: Store,
    dir: PathBuf,
    entries: BTreeSet<String>,
    // One lease per first hex digit, shared across steps through all retries.
    leases: Vec<Arc<FileLock>>,
}

// The store lock serializes acquisition with eviction, including across
// processes. Keep at most 16 live shared descriptors per store in this one.
fn shared(path: &Path) -> Result<Arc<FileLock>> {
    static LIVE: Mutex<BTreeMap<PathBuf, Weak<FileLock>>> = Mutex::new(BTreeMap::new());
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lock) = live.get(path).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    live.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(FileLock::shared(path)?);
    live.insert(path.to_owned(), Arc::downgrade(&lock));
    Ok(lock)
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

fn key(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn directory(path: &Path) -> Result<()> {
    if path.symlink_metadata()?.is_dir() {
        Ok(())
    } else {
        Err(Error::other("expected a directory without links"))
    }
}

impl Store {
    pub(crate) fn new(root: &Path, age: u64, repo: &str, run: &Value, build: &Value) -> Self {
        // Builder resolves artifact and release on main. Exclude a pack
        // testing another build and work reused from another producer.
        let publish = run["kind"] == "release"
            && matches!(
                run["purpose"].as_str(),
                Some("artifact" | "release" | "nightly")
            )
            && run["for"].is_null()
            && matches!(build["purpose"].as_str(), Some("artifact" | "release"))
            && build["repo"] == repo
            && build["head"].is_string()
            && build["head"] == build["base_sha"]
            && build["reused"].is_null()
            && build["without"].is_null();
        Self {
            root: root.join("test-reuse"),
            repo: hex::encode(Sha256::digest(repo.as_bytes())),
            publish,
            age: Duration::from_secs(age),
        }
    }

    fn lock(&self) -> Result<FileLock> {
        match fs::create_dir(&self.root) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => directory(&self.root)?,
            other => other?,
        }
        FileLock::lock(&self.lock_path(".lock")?)
    }

    fn lock_path(&self, name: &str) -> Result<PathBuf> {
        let lock = self.root.join(name);
        match lock.symlink_metadata() {
            Ok(m) if m.is_file() && m.nlink() == 1 => (),
            Ok(_) => return Err(Error::other("invalid store lock")),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        Ok(lock)
    }

    fn shard(&self, digit: char) -> Result<PathBuf> {
        self.lock_path(&format!(".readers-{digit}"))
    }

    pub(crate) fn view(&self, dir: PathBuf, now: SystemTime) -> View {
        let mut view = View {
            store: self.clone(),
            dir,
            entries: BTreeSet::new(),
            leases: Vec::new(),
        };
        if let Err(e) = view.load(now) {
            view.entries.clear();
            view.leases.clear();
            tracing::warn!(%e, "could not read reusable test entries");
        }
        view
    }
}

impl View {
    // The store lock covers staging, rename and lease acquisition. A stage
    // found under it was abandoned. No store lock spans a test.
    fn load(&mut self, now: SystemTime) -> Result<()> {
        let store = &self.store;
        let _guard = store.lock()?;
        let mut shards = BTreeSet::new();
        for entry in fs::read_dir(&store.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let path = entry.path();
            if name.starts_with(".making-") {
                cleanup::task(&path)?;
                continue;
            }
            let Some((repo, id)) = name.split_once('-') else {
                continue;
            };
            if !key(repo) || !key(id) || !entry.file_type()?.is_dir() {
                continue;
            }
            let digit = char::from(id.as_bytes()[0]);
            let expired = now
                .duration_since(entry.metadata()?.modified()?)
                .unwrap_or_default()
                >= store.age;
            if expired {
                if let Some(_exclusive) = FileLock::try_lock(&store.shard(digit)?)? {
                    // Interrupted deletion must leave no visible partial entry.
                    let old = store.root.join(".making-expired");
                    cleanup::task(&old)?;
                    fs::rename(&path, &old)?;
                    cleanup::task(&old)?;
                }
            } else if repo == store.repo {
                self.entries.insert(id.to_owned());
                shards.insert(digit);
            }
        }
        // Sweep first so this view cannot pin expired siblings of its keys.
        for digit in shards {
            self.leases.push(shared(&store.shard(digit)?)?);
        }
        Ok(())
    }

    pub(crate) fn seed(&self, cancel: &Cancel) -> Result<()> {
        fs::create_dir(&self.dir)?;
        for id in &self.entries {
            let source = self
                .store
                .root
                .join(format!("{}-{id}", self.store.repo))
                .join("data");
            let target = self.dir.join(id);
            if let Err(e) = copy_tree(&source, &target, cancel, 0) {
                cleanup::task(&target)?;
                tracing::warn!(%e, "could not copy reusable test entry");
            }
            if cancel.is_cancelled() {
                return Err(Error::other("cancelled"));
            }
        }
        Ok(())
    }

    pub(crate) fn finish(&self, passed: bool, cancel: &Cancel) {
        if passed
            && self.store.publish
            && !self.store.age.is_zero()
            && let Err(e) = self.publish(cancel)
        {
            tracing::warn!(%e, "could not save reusable test entries");
        }
        if let Err(e) = cleanup::task(&self.dir) {
            tracing::warn!(%e, "could not remove private test entries");
        }
    }

    fn publish(&self, cancel: &Cancel) -> Result<()> {
        // Only after cap has drained the attempt. Even the private root
        // could have been replaced with a link.
        directory(&self.dir)?;
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|s| key(s)) else {
                continue;
            };
            if self.entries.contains(id) || !entry.file_type()?.is_dir() {
                continue;
            }
            let _guard = self.store.lock()?;
            let dest = self.store.root.join(format!("{}-{id}", self.store.repo));
            match dest.symlink_metadata() {
                Ok(_) => continue,
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            let stage = tempfile::Builder::new()
                .prefix(".making-")
                .tempdir_in(&self.store.root)?;
            if let Err(e) = copy_tree(&entry.path(), &stage.path().join("data"), cancel, 0) {
                tracing::warn!(%e, "discarded incomplete test entry");
                continue;
            }
            if cancel.is_cancelled() {
                break;
            }
            fs::rename(stage.path(), dest)?;
        }
        Ok(())
    }
}

// Both sources are quiescent: a leased entry or a drained private attempt.
// Recreate only ordinary files and directories, with no shared inodes.
fn copy_tree(from: &Path, to: &Path, cancel: &Cancel, depth: usize) -> Result<()> {
    if depth >= 64 || cancel.is_cancelled() {
        return Err(Error::other("entry too deep or cancelled"));
    }
    directory(from)?;
    fs::create_dir(to)?;
    for child in fs::read_dir(from)? {
        let child = child?;
        let dest = to.join(child.file_name());
        let meta = child.path().symlink_metadata()?;
        if meta.is_dir() {
            copy_tree(&child.path(), &dest, cancel, depth + 1)?;
        } else if meta.is_file() && meta.nlink() == 1 && !cancel.is_cancelled() {
            copy_file(&child.path(), &dest, &meta)?;
        } else {
            return Err(Error::other("unsupported test entry"));
        }
    }
    Ok(())
}

fn copy_file(from: &Path, to: &Path, meta: &fs::Metadata) -> Result<()> {
    // Scratch and the store may disagree on which names are distinct.
    let mut input = fs::File::open(from)?;
    let mut output = fs::File::create_new(to)?;
    if std::io::copy(&mut input, &mut output)? != meta.len() {
        return Err(Error::other("short entry copy"));
    }
    output.set_permissions(fs::Permissions::from_mode(0o600 | (meta.mode() & 0o100)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;

    fn store(root: &Path, purpose: &str) -> Store {
        let run = json!({"kind":"release","purpose":purpose});
        let build = json!({"repo":"demo","purpose":purpose,"head":"a".repeat(40),"base_sha":"a".repeat(40)});
        Store::new(root, 2, "demo", &run, &build)
    }

    fn make(view: &View, value: &str) {
        let stage = view.dir.join(".making-one");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("lib"), value).unwrap();
        fs::rename(stage, view.dir.join("a".repeat(64))).unwrap();
    }

    #[test]
    fn readers_share_bounded_leases_and_drop_partial_acquisitions() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), "artifact");
        let now = SystemTime::UNIX_EPOCH;
        let view = |name: &str| store.view(root.path().join(name), now);
        let writer = view("writer");
        let cancel = Cancel::default();
        writer.seed(&cancel).unwrap();
        for digit in "0123456789abcdef".chars() {
            for n in 0..4 {
                fs::create_dir(writer.dir.join(format!("{digit}{n:063x}"))).unwrap();
            }
        }
        writer.finish(true, &cancel);
        let first = view("first");
        let second = view("second");
        assert_eq!(first.entries.len(), 64);
        assert_eq!(first.leases.len(), 16);
        assert_eq!(second.leases.len(), 16);
        for (a, b) in first.leases.iter().zip(&second.leases) {
            assert!(Arc::ptr_eq(a, b));
        }
        drop((first, second));

        // Acquisition is in digit order. Refuse the last lock after the
        // others have been taken, then check the first is already free.
        let last = store.shard('f').unwrap();
        fs::remove_file(&last).unwrap();
        symlink(root.path(), last).unwrap();
        let failed = view("failed");
        assert!(failed.entries.is_empty());
        assert!(failed.leases.is_empty());
        assert!(
            FileLock::try_lock_existing(&store.shard('0').unwrap())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_copy_never_overwrites_an_earlier_name() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::write(&source, "one").unwrap();
        let meta = source.metadata().unwrap();
        let dest = root.path().join("Lib");
        copy_file(&source, &dest, &meta).unwrap();
        fs::write(&source, "two").unwrap();
        // Exercise actual case folding where available and simulate the
        // same destination on case-sensitive hosts.
        let lower = root.path().join("lib");
        let alias = if lower.exists() { &lower } else { &dest };
        assert_eq!(
            copy_file(&source, alias, &meta).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(dest).unwrap(), "one");
    }

    #[test]
    fn overlapping_writers_expiry_and_interruption() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), "artifact");
        let cancel = Cancel::default();
        let begin = |name: &str, now| {
            let view = store.view(root.path().join(name), now);
            view.seed(&cancel).unwrap();
            view
        };
        let early = SystemTime::UNIX_EPOCH;
        let first = begin("first", early);
        let second = begin("second", early);
        make(&first, "one");
        make(&second, "two");
        let id = "a".repeat(64);
        assert!(!begin("before", early).dir.join(&id).exists());
        first.finish(true, &cancel);
        let active = begin("active", early);
        second.finish(true, &cancel);
        let read = |v: &View| fs::read_to_string(v.dir.join(&id).join("lib")).unwrap();
        assert_eq!(read(&active), "one");
        let stopped = begin("stopped", early);
        fs::create_dir(stopped.dir.join(".making-two")).unwrap();
        stopped.finish(false, &cancel);
        assert!(!stopped.dir.exists());
        drop(stopped);

        let stage = store.root.join(".making-two");
        fs::create_dir(&stage).unwrap();
        symlink(&active.dir, stage.join("outside")).unwrap();
        assert_eq!(read(&begin("winner", early)), "one");
        assert!(!stage.exists());
        let entry = store.root.join(format!("{}-{id}", store.repo));
        let expiry = entry.metadata().unwrap().modified().unwrap() + store.age;
        assert!(!begin("expired", expiry).dir.join(&id).exists());
        assert!(entry.exists());
        assert_eq!(read(&active), "one");
        drop(active);
        assert!(!begin("after", expiry).dir.join(&id).exists());
        assert!(!entry.exists());
    }

    #[test]
    fn competing_publications_are_whole() {
        let root = tempfile::tempdir().unwrap();
        let store = store(root.path(), "artifact");
        let cancel = Cancel::default();
        let id = "a".repeat(64);
        let begin = |name: &str| {
            let view = store.view(root.path().join(name), SystemTime::UNIX_EPOCH);
            view.seed(&cancel).unwrap();
            view
        };
        let together = std::sync::Barrier::new(3);
        let [one, two] = ["one", "two"].map(|name| {
            let view = begin(name);
            make(&view, name);
            fs::write(view.dir.join(&id).join("second"), name).unwrap();
            view
        });
        let write = |view: &View| {
            together.wait();
            view.finish(true, &cancel);
        };
        let check = |view: View, required: bool| {
            let path = view.dir.join(&id);
            if required || path.exists() {
                let first = fs::read_to_string(path.join("lib")).unwrap();
                assert!(matches!(first.as_str(), "one" | "two"));
                assert_eq!(fs::read_to_string(path.join("second")).unwrap(), first);
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(|| write(&one));
            scope.spawn(|| write(&two));
            together.wait();
            check(begin("during"), false);
        });
        check(begin("after"), true);
    }

    #[test]
    fn only_landed_producers_and_plain_files() {
        let root = tempfile::tempdir().unwrap();
        let cancel = Cancel::default();
        let now = SystemTime::UNIX_EPOCH;
        let trusted = store(root.path(), "release");
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        for purpose in ["gate", "ready", "custom", "iterate"] {
            let view = store(root.path(), purpose).view(root.path().join(purpose), now);
            view.seed(&cancel).unwrap();
            make(&view, "poison");
            view.finish(true, &cancel);
        }
        let view = trusted.view(root.path().join("trusted"), now);
        assert!(view.entries.is_empty());
        view.seed(&cancel).unwrap();
        make(&view, "one");
        symlink(&outside, view.dir.join("a".repeat(64)).join("link")).unwrap();
        view.finish(true, &cancel);
        assert!(
            trusted
                .view(root.path().join("later"), now)
                .entries
                .is_empty()
        );
        assert!(outside.is_dir());

        let linked = tempfile::tempdir().unwrap();
        let store = store(linked.path(), "artifact");
        symlink(&outside, &store.root).unwrap();
        let view = store.view(linked.path().join("step"), now);
        view.seed(&cancel).unwrap();
        make(&view, "one");
        view.finish(true, &cancel);
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }
}
