//! Persistent copies are private to Tester. Cap only sees scratch.
use super::cleanup;
use crate::{exec::Cancel, lock::FileLock};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufWriter, Error, ErrorKind, Result, Write},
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
    /// Fixed main runs get a private empty directory without reading, sweeping,
    /// or publishing the host's store.
    cold: bool,
}

pub(crate) struct View {
    store: Store,
    dir: PathBuf,
    entries: BTreeSet<String>,
    // Drop the list before releasing the process lock.
    pins: Option<(tempfile::TempPath, Arc<Readers>)>,
}

// One open descriptor per store in this process, regardless of the number
// of concurrent views or keys. Only the store lock holder creates or sweeps
// reader directories. A crash leaves an unlocked directory for the next sweep.
struct Readers {
    dir: PathBuf,
    _lock: FileLock,
}

fn readers(root: &Path) -> Result<Arc<Readers>> {
    static LIVE: Mutex<BTreeMap<PathBuf, Weak<Readers>>> = Mutex::new(BTreeMap::new());
    let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(owner) = live.get(root).and_then(Weak::upgrade) {
        return Ok(owner);
    }
    live.retain(|_, owner| owner.strong_count() > 0);
    let dir = tempfile::Builder::new()
        .prefix(".reader-")
        .tempdir_in(root)?;
    let lock = FileLock::lock(&dir.path().join(".lock"))?;
    let owner = Arc::new(Readers {
        dir: dir.keep(),
        _lock: lock,
    });
    live.insert(root.to_owned(), Arc::downgrade(&owner));
    Ok(owner)
}

fn protect_readers(dir: &Path, expired: &mut BTreeSet<String>) -> Result<()> {
    if let Some(_abandoned) = FileLock::try_lock(&Store::lock_path(dir)?)? {
        cleanup::task(dir)?;
        return Ok(());
    }
    if expired.is_empty() {
        return Ok(());
    }
    for file in fs::read_dir(dir)? {
        let file = file?;
        if !file.file_name().as_encoded_bytes().starts_with(b"pins-") {
            continue;
        }
        // A view can end during the sweep. Its immutable list either
        // disappears before open or remains readable through our handle.
        let path = file.path();
        let read = || {
            let meta = path.symlink_metadata()?;
            if !meta.is_file() || meta.nlink() != 1 {
                return Err(Error::other("invalid reader list"));
            }
            fs::read_to_string(&path)
        };
        match read() {
            Ok(list) => {
                for key in list.lines() {
                    expired.remove(key);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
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
    pub(crate) fn cold() -> Self {
        Self {
            root: PathBuf::new(),
            repo: String::new(),
            publish: false,
            age: Duration::ZERO,
            cold: true,
        }
    }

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
            cold: false,
        }
    }

    fn lock(&self) -> Result<FileLock> {
        match fs::create_dir(&self.root) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => directory(&self.root)?,
            other => other?,
        }
        FileLock::lock(&Self::lock_path(&self.root)?)
    }

    fn lock_path(dir: &Path) -> Result<PathBuf> {
        let lock = dir.join(".lock");
        match lock.symlink_metadata() {
            Ok(m) if m.is_file() && m.nlink() == 1 => (),
            Ok(_) => return Err(Error::other("invalid store lock")),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        Ok(lock)
    }

    pub(crate) fn view(&self, dir: PathBuf, now: SystemTime) -> View {
        let mut view = View {
            store: self.clone(),
            dir,
            entries: BTreeSet::new(),
            pins: None,
        };
        if !self.cold
            && let Err(e) = view.load(now)
        {
            view.entries.clear();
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
        let mut owners = Vec::new();
        let mut expired = BTreeSet::new();
        for entry in fs::read_dir(&store.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let path = entry.path();
            if name.starts_with(".making-") {
                cleanup::task(&path)?;
                continue;
            }
            if name.starts_with(".reader-") && entry.file_type()?.is_dir() {
                owners.push(path);
                continue;
            }
            let Some((repo, id)) = name.split_once('-') else {
                continue;
            };
            if !key(repo) || !key(id) || !entry.file_type()?.is_dir() {
                continue;
            }
            let age = now
                .duration_since(entry.metadata()?.modified()?)
                .unwrap_or_default();
            if age >= store.age {
                expired.insert(name.to_owned());
            } else if repo == store.repo {
                self.entries.insert(id.to_owned());
            }
        }
        // No new reader can pin an expired entry. Only the exact lists
        // acquired before expiry can defer removal.
        for owner in owners {
            protect_readers(&owner, &mut expired)?;
        }
        for name in expired {
            let old = store.root.join(".making-expired");
            fs::rename(store.root.join(name), &old)?;
            cleanup::task(&old)?;
        }
        if !self.entries.is_empty() {
            let owner = readers(&store.root)?;
            let mut list = tempfile::Builder::new()
                .prefix("pins-")
                .tempfile_in(&owner.dir)?;
            {
                let mut writer = BufWriter::new(&mut list);
                for id in &self.entries {
                    writeln!(writer, "{}-{id}", store.repo)?;
                }
                writer.flush()?;
            }
            self.pins = Some((list.into_temp_path(), owner));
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
    fn readers_share_one_lock_and_recover_abandoned_lists() {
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
        let (list, owner) = first.pins.as_ref().unwrap();
        let (other, same) = second.pins.as_ref().unwrap();
        assert!(Arc::ptr_eq(owner, same));
        assert_ne!(list.to_path_buf(), other.to_path_buf());
        let abandoned = owner.dir.clone();
        fs::copy(list, abandoned.join("pins-orphan")).unwrap();
        drop((first, second));
        assert_eq!(view("after").entries.len(), 64);
        assert!(!abandoned.exists());

        let broken = store.root.join(".reader-broken");
        fs::create_dir(&broken).unwrap();
        symlink(root.path(), broken.join(".lock")).unwrap();
        let failed = view("failed");
        assert!(failed.entries.is_empty());
        assert!(failed.pins.is_none());
        assert!(
            FileLock::try_lock_existing(&store.root.join(".lock"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn overlapping_readers_of_another_key_do_not_delay_republication() {
        let root = tempfile::tempdir().unwrap();
        let a = store(root.path(), "artifact");
        let b = Store::new(
            root.path(),
            2,
            "other",
            &json!({"kind":"release","purpose":"artifact"}),
            &json!({"repo":"other","purpose":"artifact","head":"a".repeat(40),"base_sha":"a".repeat(40)}),
        );
        let cancel = Cancel::default();
        let begin = |store: &Store, name: &str, now| {
            let view = store.view(root.path().join(name), now);
            view.seed(&cancel).unwrap();
            view
        };
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let expiry = start + a.age;
        let published = |store: &Store, key: &str, at| {
            let path = store.root.join(format!("{}-{key}", store.repo));
            fs::File::open(&path).unwrap().set_modified(at).unwrap();
            path
        };
        let id = "a".repeat(64);
        let sibling = format!("a{}", "b".repeat(63));
        let first = begin(&a, "first", start);
        make(&first, "old");
        first.finish(true, &cancel);
        let entry = published(&a, &id, start);
        let original = begin(&a, "original", start);
        let next = start + Duration::from_secs(1);
        let fresh = begin(&b, "fresh", next);
        make(&fresh, "other");
        fs::rename(fresh.dir.join(&id), fresh.dir.join(&sibling)).unwrap();
        fresh.finish(true, &cancel);
        let other = published(&b, &sibling, next);
        let left = begin(&b, "left", next);
        let right = begin(&b, "right", expiry);
        assert!(entry.exists());
        assert!(!begin(&a, "miss", expiry).dir.join(&id).exists());
        assert_eq!(
            fs::read_to_string(original.dir.join(&id).join("lib")).unwrap(),
            "old"
        );
        drop(original);
        let rebuild = begin(&a, "rebuild", expiry);
        assert!(!entry.exists());
        make(&rebuild, "new");
        rebuild.finish(true, &cancel);
        assert_eq!(published(&a, &id, expiry), entry);
        assert!(other.exists());
        let later = begin(&a, "later", expiry);
        assert_eq!(
            fs::read_to_string(later.dir.join(id).join("lib")).unwrap(),
            "new"
        );
        for active in [left, right] {
            assert_eq!(
                fs::read_to_string(active.dir.join(&sibling).join("lib")).unwrap(),
                "other"
            );
        }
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
