// Keep the directories checked at preflight open. Walk from the service home
// without following links and reject a different directory on subsequent use.
use crate::refusal::Found;
use anyhow::{Context as _, Result, ensure};
use hgl_ai_kit::hub::new_id;
use rustix::{
    fs::{
        Access, AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, accessat, mkdirat, open, openat,
        renameat_with, statat, unlinkat,
    },
    io::Errno,
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs::{File, Metadata},
    io::Write,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

const DIRECTORY: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The largest managed file `read` accepts.
pub const READ_LIMIT: usize = 16 * 1024 * 1024;

pub struct Managed {
    home: PathBuf,
    uid: u32,
    pinned: RefCell<BTreeMap<PathBuf, File>>,
}

#[cfg(test)]
thread_local! {
    /// How many files are still written before a run is cut off.
    pub static CUT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
type Act = Box<dyn FnOnce() -> Result<()>>;
#[cfg(test)]
thread_local! {
    /// What happens once, after so many more files are written.
    pub static MEANWHILE: RefCell<Option<(usize, Act)>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// The blocks that the disk states for each file. Some filesystems state the real number
    /// only a while after the write.
    pub static BLOCKS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub fn cut() -> Result<()> {
    let due = MEANWHILE.with_borrow_mut(|next| {
        let (left, act) = next.take()?;
        if left == 0 {
            return Some(act);
        }
        *next = Some((left - 1, act));
        None
    });
    if let Some(act) = due {
        act()?;
    }
    if let Some(left) = CUT.get() {
        ensure!(left > 0, "cut off");
        CUT.set(Some(left - 1));
    }
    Ok(())
}

impl Managed {
    pub fn new(home: &Path, uid: u32) -> Self {
        Self {
            home: home.into(),
            uid,
            pinned: RefCell::default(),
        }
    }

    pub fn dir(&self, path: &Path) -> Result<File> {
        let opened = open(&self.home, DIRECTORY, Mode::empty());
        let mut file = File::from(opened.with_context(|| no_folder(&self.home))?);
        let mut current = self.home.clone();
        self.check(&current, &file)?;
        for part in path.strip_prefix(&self.home)?.iter() {
            current.push(part);
            let opened = openat(file, part, DIRECTORY, Mode::empty());
            file = File::from(opened.with_context(|| no_folder(&current))?);
            self.check(&current, &file)?;
        }
        Ok(file)
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// Only the last component may be absent.
    pub fn optional_dir(&self, path: &Path) -> Result<Option<File>> {
        let parent = self.dir(path.parent().context("missing parent")?)?;
        let name = path.file_name().context("missing directory name")?;
        let dir = match openat(&parent, name, DIRECTORY, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e).with_context(|| no_folder(path)),
        };
        self.check(path, &dir)?;
        Ok(Some(dir))
    }

    fn check(&self, path: &Path, file: &File) -> Result<()> {
        let m = file.metadata()?;
        let found = Found::new(&m).owner(self.uid).closed();
        let found = found.any(0o100, "its owner enter it");
        found.accept("unsafe directory", path)?;
        let mut pinned = self.pinned.borrow_mut();
        if let Some(old) = pinned.get(path) {
            let before = old.metadata()?;
            ensure!(
                before.ino() == m.ino() && before.dev() == m.dev(),
                "directory replaced: {}",
                path.display()
            );
        } else {
            pinned.insert(path.into(), file.try_clone()?);
        }
        Ok(())
    }

    /// Forget the directories below `root`. An archive grows without bound,
    /// so its directories stay open only while one of its files is handled.
    pub fn release_below(&self, root: &Path) {
        self.pinned
            .borrow_mut()
            .retain(|path, _| path == root || !path.starts_with(root));
    }

    pub fn destination(&self, path: &Path) -> Result<File> {
        let dir = self.dir(path)?;
        let mode = dir.metadata()?.mode() & 0o7777;
        ensure!(
            mode & 0o700 == 0o700,
            "destination requires owner rwx: {} has mode {mode:04o}",
            path.display()
        );
        accessat(
            &dir,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )
        .with_context(|| format!("this login cannot write to {}", path.display()))?;
        Ok(dir)
    }

    pub fn mkdir(&self, path: &Path) -> Result<()> {
        let dir = self.destination(path.parent().unwrap())?;
        mkdirat(&dir, path.file_name().unwrap(), Mode::RWXU)?;
        dir.sync_all()?;
        self.destination(path)?;
        Ok(())
    }

    /// How the owner, the mode and the links differ from those of what is made here.
    pub fn unlike(&self, m: &Metadata, wanted: u32) -> Option<String> {
        let found = Found::new(m).owner(self.uid).mode(wanted);
        found.one_link().wrong()
    }

    pub fn read(&self, path: &Path) -> Result<Option<String>> {
        let dir = self.dir(path.parent().unwrap())?;
        let file = match crate::files::open_at(&dir, path.file_name().unwrap()) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot open {}", path.display())),
        };
        let m = file.metadata()?;
        let found = Found::new(&m).file().owner(self.uid).mode(0o600);
        found.one_link().accept("unsafe managed file", path)?;
        let at = path.display();
        let bytes = crate::files::read_bounded(file, READ_LIMIT as u64);
        let bytes = bytes.with_context(|| format!("cannot read {at}"))?;
        let bytes = bytes.with_context(|| format!("oversized managed file: {at}"))?;
        let text = String::from_utf8(bytes);
        Ok(Some(text.with_context(|| format!("{at} is not UTF-8"))?))
    }

    pub fn write(&self, path: &Path, data: &str, previous: Option<&str>) -> Result<()> {
        self.put(path, data, || {
            let Some(expected) = previous else {
                return Ok(RenameFlags::NOREPLACE);
            };
            ensure!(
                self.read(path)?.as_deref() == Some(expected),
                "managed file changed: {}",
                path.display()
            );
            Ok(RenameFlags::empty())
        })
    }

    /// Put a new file in the place of any that is there, also of one that `read` refuses. The
    /// caller holds what keeps others from writing it.
    pub fn replace(&self, path: &Path, data: &str) -> Result<()> {
        self.put(path, data, || Ok(RenameFlags::empty()))
    }

    /// `how` is asked once the new file is whole.
    fn put(
        &self,
        path: &Path,
        data: &str,
        how: impl FnOnce() -> Result<RenameFlags>,
    ) -> Result<()> {
        let parent = path.parent().unwrap();
        let dir = self.destination(parent)?;
        // A torn first write must leave the unclaimed store empty.
        let stage = if path.ends_with("admin.cred") {
            self.destination(parent.parent().unwrap())?
        } else {
            dir.try_clone()?
        };
        let tmp = format!(".hgl-v3-{}", new_id());
        let mut file = File::from(openat(
            &stage,
            tmp.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let result = (|| -> Result<()> {
            file.write_all(data.as_bytes())?;
            file.sync_all()?;
            let flags = how()?;
            #[cfg(test)]
            cut()?;
            renameat_with(&stage, tmp.as_str(), &dir, path.file_name().unwrap(), flags)?;
            dir.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = unlinkat(&stage, tmp.as_str(), AtFlags::empty());
        }
        result
    }

    pub fn remove_temp(&self, path: &Path) -> Result<()> {
        unlinkat(
            self.dir(path.parent().unwrap())?,
            path.file_name().unwrap(),
            AtFlags::empty(),
        )?;
        Ok(())
    }

    /// Returns what the message blocks of the hub's streams occupy on the disk, in bytes.
    pub fn check_store(&self, root: &Path) -> Result<u64> {
        let parent = self.dir(root)?;
        let at = &root.join("store");
        let dir = match openat(&parent, "store", DIRECTORY, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(0),
            Err(e) => return Err(e).with_context(|| no_folder(at)),
        };
        self.check(at, &dir)?;
        let tree = Tree {
            at,
            uid: self.uid,
            device: parent.metadata()?.dev(),
            access: Access::WRITE_OK,
        };
        tree.check(&dir, Path::new(""))
    }
}

fn no_folder(path: &Path) -> String {
    format!("cannot open the folder {}", path.display())
}

const STREAMS: &str = "jetstream/HUB/streams";

/// `STREAM/msgs/NUMBER.blk`, where the server keeps the messages of a stream.
fn is_message_block(path: &Path) -> bool {
    let Ok(stream) = path.strip_prefix(STREAMS) else {
        return false;
    };
    let parts: Vec<_> = stream.iter().skip(1).collect();
    let [msgs, file] = parts[..] else {
        return false;
    };
    let number = file.to_str().and_then(|name| name.strip_suffix(".blk"));
    msgs == "msgs" && number.is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
}

/// What a file of `length` bytes takes of the disk. On a compressed filesystem, or with
/// holes, that is less than its length. A block is 512 bytes here on every filesystem.
fn occupied(length: u64, blocks: u64) -> u64 {
    #[cfg(test)]
    let blocks = BLOCKS.get().unwrap_or(blocks);
    length.min(blocks.saturating_mul(512))
}

// JetStream creates missing directories. A regular file in their place
// passes nats-server -t but prevents startup or stream recovery.
fn requires_directory(path: &Path) -> bool {
    for dir in ["jetstream", "jetstream/HUB", STREAMS] {
        if path == Path::new(dir) {
            return true;
        }
    }
    let Ok(stream) = path.strip_prefix(STREAMS) else {
        return false;
    };
    let mut parts = stream.iter().skip(1);
    match parts.next() {
        None => true,
        Some(name) if name == "msgs" => parts.next().is_none(),
        Some(name) if name == "obs" => parts.count() <= 1,
        _ => false,
    }
}

// Cold images may be mounted read-only. Keep the same ownership,
// device, type and traversal requirements as the active store.
pub(crate) fn check_snapshot(dir: &File, at: &Path) -> Result<()> {
    let tree = Tree {
        at,
        uid: unsafe { libc::geteuid() },
        device: dir.metadata()?.dev(),
        access: Access::READ_OK,
    };
    tree.check(dir, Path::new(""))?;
    Ok(())
}

/// A store at the path `at`, and what each folder and file in it must meet.
struct Tree<'a> {
    at: &'a Path,
    uid: u32,
    device: u64,
    access: Access,
}

impl Tree<'_> {
    /// All that a folder of the store must meet, which is `relative` to it.
    fn folder(&self, found: Found, relative: &Path) -> Found {
        found
            .also(relative.components().count() < 64, "it is too deep")
            .owner(self.uid)
            .device(self.device)
            .closed()
            .usable()
    }

    /// The folder `dir` of the store, which is `relative` to it, and all below.
    /// Returns what the message blocks in it occupy on the disk, in bytes.
    fn check(&self, dir: &File, relative: &Path) -> Result<u64> {
        let mut used = 0;
        let m = dir.metadata()?;
        // No slash at the end of the store's own path.
        let at: PathBuf = self.at.join(relative).components().collect();
        self.folder(Found::new(&m), relative)
            .accept("unsafe store directory", &at)?;
        accessat(dir, ".", self.access | Access::EXEC_OK, AtFlags::EACCESS)
            .with_context(|| format!("this login cannot use {}", at.display()))?;
        let entries = Dir::read_from(dir);
        for entry in entries.with_context(|| format!("cannot list {}", at.display()))? {
            let entry = entry.with_context(|| format!("cannot list {}", at.display()))?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let below = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
            let (path, at) = (relative.join(below), at.join(below));
            let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW);
            let stat = stat.with_context(|| format!("cannot look at {}", at.display()))?;
            let kind = FileType::from_raw_mode(stat.st_mode);
            if kind == FileType::Directory {
                // Before it is opened, which its mode can prevent.
                let found = self.folder(Found::of(&stat), &path);
                found.accept("unsafe store directory", &at)?;
                let child = openat(dir, name, DIRECTORY, Mode::empty());
                let child = File::from(child.with_context(|| no_folder(&at))?);
                used += self.check(&child, &path)?;
                continue;
            }
            let file = kind == FileType::RegularFile;
            let placed = !file || !requires_directory(&path);
            Found::of(&stat)
                .also(file, "it is no plain file or folder")
                .also(placed, "it is a file in place of a JetStream directory")
                .owner(self.uid)
                .device(self.device)
                .closed()
                .one_link()
                .accept("unsafe store entry", &at)?;
            if is_message_block(&path) {
                used += occupied(stat.st_size as u64, stat.st_blocks as u64);
            }
        }
        Ok(used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refusal::tests::{chmod, file, place, why};
    use crate::test_dirs::private_dir;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::fs;

    #[test]
    fn a_refused_folder_or_file_is_named_with_what_is_wrong() {
        let (_dir, home, uid) = place();
        let managed = Managed::new(&home, uid);
        let sub = home.join("sub");
        managed.mkdir(&sub).unwrap();
        let at = sub.display();
        chmod(&sub, 0o770);
        assert_eq!(
            why(managed.dir(&sub)),
            format!("unsafe directory {at}: its mode 0770 lets others write it")
        );
        chmod(&sub, 0o500);
        assert_eq!(
            why(managed.destination(&sub)),
            format!("destination requires owner rwx: {at} has mode 0500")
        );
        chmod(&sub, 0o700);
        let path = sub.join("file");
        file(&path, "old", 0o644);
        let file_at = path.display();
        assert_eq!(
            why(managed.read(&path)),
            format!("unsafe managed file {file_at}: its mode is 0644, not 0600")
        );
        // All at once.
        fs::hard_link(&path, home.join("second")).unwrap();
        assert_eq!(
            why(managed.read(&path)),
            format!(
                "unsafe managed file {file_at}: its mode is 0644, not 0600, and it has 2 hard \
                 links, not 1"
            )
        );
        fs::remove_file(home.join("second")).unwrap();
        chmod(&path, 0o600);
        assert_eq!(
            why(managed.write(&path, "new", Some("other"))),
            format!("managed file changed: {file_at}")
        );
        fs::write(&path, b"\xff").unwrap();
        let said = why(managed.read(&path));
        assert!(
            said.starts_with(&format!("{file_at} is not UTF-8: ")),
            "{said}"
        );
        // A failed open of a secret, as the command prints it.
        let link = sub.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let e = crate::client::secret(&home, &link).unwrap_err();
        for said in [crate::failure(&e, false), crate::failure(&e, true)] {
            let at = format!("cannot open {}: ", link.display());
            assert!(said.contains(&at) && said.contains("os error"), "{said}");
        }
        for said in [why(managed.dir(&path)), why(managed.optional_dir(&path))] {
            assert!(
                said.starts_with(&format!("cannot open the folder {file_at}: "))
                    && said.contains("os error 20"),
                "{said}"
            );
        }
        fs::rename(&sub, home.join("moved")).unwrap();
        fs::create_dir(&sub).unwrap();
        chmod(&sub, 0o700);
        assert_eq!(why(managed.dir(&sub)), format!("directory replaced: {at}"));
    }

    #[test]
    fn a_refused_entry_of_the_store_is_named_with_what_is_wrong() {
        let (_dir, home, uid) = place();
        let store = home.join("store");
        fs::create_dir(&store).unwrap();
        chmod(&store, 0o700);
        let check = || why(Managed::new(&home, uid).check_store(&home));
        let path = store.join("entry");
        let at = path.display();
        file(&path, "", 0o620);
        assert_eq!(
            check(),
            format!("unsafe store entry {at}: its mode 0620 lets others write it")
        );
        // All at once.
        fs::hard_link(&path, home.join("second")).unwrap();
        assert_eq!(
            check(),
            format!(
                "unsafe store entry {at}: its mode 0620 lets others write it, and it has 2 hard \
                 links, not 1"
            )
        );
        chmod(&path, 0o600);
        assert_eq!(
            check(),
            format!("unsafe store entry {at}: it has 2 hard links, not 1")
        );
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&home, &path).unwrap();
        // The mode of a link is 0777 on Linux, which is refused too.
        let said = check();
        let wanted = format!("unsafe store entry {at}: it is no plain file or folder");
        assert!(said.starts_with(&wanted), "{said}");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        chmod(&path, 0o500);
        assert_eq!(
            check(),
            format!("unsafe store directory {at}: its owner cannot read, write and enter it")
        );
        // Both at once.
        chmod(&path, 0o520);
        assert_eq!(
            check(),
            format!(
                "unsafe store directory {at}: its mode 0520 lets others write it, and its owner \
                 cannot read, write and enter it"
            )
        );
        chmod(&path, 0o700);
        let open = File::open(&store).unwrap();
        let tree = Tree {
            at: &store,
            uid: uid + 1,
            device: 0,
            access: Access::READ_OK,
        };
        assert_eq!(
            why(tree.check(&open, Path::new(""))),
            format!(
                "unsafe store directory {}: UID {uid} owns it, not {}, and it is on another \
                 file system",
                store.display(),
                uid + 1
            )
        );
        let streams = store.join("jetstream");
        file(&streams, "", 0o600);
        assert_eq!(
            check(),
            format!(
                "unsafe store entry {}: it is a file in place of a JetStream directory",
                streams.display()
            )
        );
        // The path is the caller's own.
        let given = why(check_snapshot(&open, Path::new("/given/store")));
        assert_eq!(
            given,
            "unsafe store entry /given/store/jetstream: it is a file in place of a JetStream \
             directory"
        );
    }

    /// hgl-ai#8401
    #[test]
    fn the_store_uses_what_its_message_blocks_occupy_and_nothing_beside_them() -> Result<()> {
        let dir = OwnedDir::new("store-use")?;
        let home = dir.path().join("service");
        let root = home.join("nats");
        for path in [&home, &root] {
            private_dir(path)?;
        }
        let managed = Managed::new(&home, home.metadata()?.uid());
        assert_eq!(managed.check_store(&root)?, 0);
        let mut at = root.join("store");
        private_dir(&at)?;
        for part in ["jetstream", "HUB", "streams", "EVT", "msgs"] {
            at.push(part);
            private_dir(&at)?;
        }
        let put = |path: PathBuf, bytes: u64| -> Result<()> {
            let file = File::create(&path)?;
            file.set_len(bytes)?;
            file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            Ok(())
        };
        // By the disk's own word: a file of holes alone is long and occupies nothing.
        put(at.join("1.blk"), 64 << 20)?;
        assert!(managed.check_store(&root)? < 1 << 20);

        BLOCKS.set(Some(8));
        for copy in ["store/copy.bak", "store/jetstream/1.blk"] {
            put(root.join(copy), 9000)?;
        }
        for copy in ["1.blk.bak", "copy.blk", ".blk", "index.db"] {
            put(at.join(copy), 9000)?;
        }
        assert_eq!(managed.check_store(&root)?, 4096);
        // No more than its length either, where the disk keeps room ahead.
        put(at.join("2.blk"), 500)?;
        assert_eq!(managed.check_store(&root)?, 4596);
        Ok(())
    }
}
