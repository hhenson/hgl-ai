// Keep the directories checked at preflight open. Walk from the service home
// without following links and reject a different directory on subsequent use.
use anyhow::{Context as _, Result, bail, ensure};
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
        let mut file = File::from(open(&self.home, DIRECTORY, Mode::empty())?);
        let mut current = self.home.clone();
        self.check(&current, &file)?;
        for part in path.strip_prefix(&self.home)?.iter() {
            current.push(part);
            file = File::from(openat(file, part, DIRECTORY, Mode::empty())?);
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
            Err(e) => return Err(e.into()),
        };
        self.check(path, &dir)?;
        Ok(Some(dir))
    }

    fn check(&self, path: &Path, file: &File) -> Result<()> {
        let m = file.metadata()?;
        ensure!(
            m.uid() == self.uid && m.mode() & 0o022 == 0 && m.mode() & 0o100 != 0,
            "unsafe directory"
        );
        let mut pinned = self.pinned.borrow_mut();
        if let Some(old) = pinned.get(path) {
            let before = old.metadata()?;
            ensure!(
                before.ino() == m.ino() && before.dev() == m.dev(),
                "directory replaced"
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
        ensure!(
            dir.metadata()?.mode() & 0o700 == 0o700,
            "destination requires owner rwx"
        );
        accessat(
            &dir,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        )?;
        Ok(dir)
    }

    pub fn mkdir(&self, path: &Path) -> Result<()> {
        let dir = self.destination(path.parent().unwrap())?;
        mkdirat(&dir, path.file_name().unwrap(), Mode::RWXU)?;
        dir.sync_all()?;
        self.destination(path)?;
        Ok(())
    }

    /// How the owner, the mode or the links differ from those of what is made here.
    pub fn unlike(&self, m: &Metadata, wanted: u32) -> Option<String> {
        let mode = m.mode() & 0o777;
        if m.uid() != self.uid {
            Some(format!("UID {} owns it, not {}", m.uid(), self.uid))
        } else if mode != wanted {
            Some(format!("its mode is {mode:04o}, not {wanted:04o}"))
        } else if m.is_file() && m.nlink() != 1 {
            Some("it has another hard link".into())
        } else {
            None
        }
    }

    pub fn read(&self, path: &Path) -> Result<Option<String>> {
        let dir = self.dir(path.parent().unwrap())?;
        let file = match crate::files::open_at(&dir, path.file_name().unwrap()) {
            Ok(file) => file,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let m = file.metadata()?;
        let wrong = if m.is_file() {
            self.unlike(&m, 0o600)
        } else {
            Some("it is no plain file".into())
        };
        if let Some(wrong) = wrong {
            bail!("unsafe managed file: {wrong}");
        }
        let bytes = crate::files::read_bounded(file, READ_LIMIT as u64)?;
        Ok(Some(String::from_utf8(
            bytes.context("oversized managed file")?,
        )?))
    }

    pub fn write(&self, path: &Path, data: &str, previous: Option<&str>) -> Result<()> {
        self.put(path, data, || {
            let Some(expected) = previous else {
                return Ok(RenameFlags::NOREPLACE);
            };
            ensure!(
                self.read(path)?.as_deref() == Some(expected),
                "managed file changed"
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

    pub fn check_store(&self, root: &Path) -> Result<()> {
        let parent = self.dir(root)?;
        let dir = match openat(&parent, "store", DIRECTORY, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        self.check(&root.join("store"), &dir)?;
        check_tree(
            &dir,
            self.uid,
            parent.metadata()?.dev(),
            Path::new(""),
            Access::WRITE_OK,
        )
    }
}

// JetStream creates missing directories. A regular file in their place
// passes nats-server -t but prevents startup or stream recovery.
fn requires_directory(path: &Path) -> bool {
    for dir in ["jetstream", "jetstream/HUB", "jetstream/HUB/streams"] {
        if path == Path::new(dir) {
            return true;
        }
    }
    let Ok(stream) = path.strip_prefix("jetstream/HUB/streams") else {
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
pub(crate) fn check_snapshot(dir: &File) -> Result<()> {
    check_tree(
        dir,
        unsafe { libc::geteuid() },
        dir.metadata()?.dev(),
        Path::new(""),
        Access::READ_OK,
    )
}

fn check_tree(dir: &File, uid: u32, device: u64, relative: &Path, access: Access) -> Result<()> {
    let m = dir.metadata()?;
    ensure!(
        relative.components().count() < 64
            && m.uid() == uid
            && m.dev() == device
            && m.mode() & 0o722 == 0o700,
        "unsafe store directory"
    );
    accessat(dir, ".", access | Access::EXEC_OK, AtFlags::EACCESS)?;
    let device_id = rustix::fs::fstat(dir)?.st_dev;
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        ensure!(
            stat.st_uid == uid && stat.st_dev == device_id && stat.st_mode & 0o022 == 0,
            "foreign store entry"
        );
        let path = relative.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => {
                let child = File::from(openat(dir, name, DIRECTORY, Mode::empty())?);
                check_tree(&child, uid, device, &path, access)?;
            }
            FileType::RegularFile if stat.st_nlink == 1 => {
                ensure!(
                    !requires_directory(&path),
                    "file in place of JetStream directory"
                );
            }
            _ => anyhow::bail!("redirected or special store entry"),
        }
    }
    Ok(())
}
