//! Private directories and files, opened without following a link, and the lock of a
//! directory. Copied from `units/install/src/files.rs`, which hgl-ai#8214 deletes.

use std::ffi::{CString, OsStr};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Error, Result};

fn other(s: &str) -> Error {
    anyhow::anyhow!("{s}")
}

/// Open the directory `path`, which has to be this login's with mode 0700 and no link.
/// `create` makes it where it is not there, but not its parents. Links among its parents are
/// followed, so the caller has to trust the path that leads to it.
pub fn directory(path: &Path, create: bool) -> Result<File> {
    // Without the `/` or `/.` at its end, with which the system follows a link there, also
    // under O_NOFOLLOW.
    let path = &path.components().collect::<PathBuf>();
    // new-copy: exception: hgl-ai#8214 deletes install's copy.
    if create {
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(_) => return Err(other("cannot create the private stack directory")),
        }
    }
    let dir = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| other("expected a private stack directory"))?;
    let m = dir
        .metadata()
        .map_err(|_| other("cannot inspect stack directory"))?;
    // SAFETY: geteuid has no preconditions.
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(other(
            "stack directories must be owned by the login user with mode 0700",
        ));
    }
    Ok(dir)
}

/// The name of an entry: one component, neither `.` nor `..`, so that it leads nowhere else.
fn entry(name: &OsStr) -> io::Result<CString> {
    let bytes = name.as_bytes();
    if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') {
        let why = "expected the name of one directory entry";
        return Err(io::Error::new(ErrorKind::InvalidInput, why));
    }
    Ok(CString::new(bytes)?)
}

fn open_with(parent: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    let name = entry(name)?;
    let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the name is terminated and parent remains open. Nothing is created, so no mode.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat handed us a fresh descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Open the entry `name` of `parent` to read it: never through a link, and without a wait
/// where it is a pipe. A path in place of a name is refused. The caller checks what it is
/// and whose.
pub fn open_at(parent: &File, name: &OsStr) -> io::Result<File> {
    open_with(parent, name, libc::O_NONBLOCK)
}

/// All of `file`, or `None` if it has more than `limit` bytes.
pub fn read_bounded(file: File, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

/// All of `file`: a plain one of this login with mode 0600 and one name, not empty and of
/// at most `limit` bytes.
pub fn read_private(file: File, limit: u64) -> Result<Vec<u8>> {
    // new-copy: exception: hgl-ai#8214 deletes install's copy.
    let invalid = || other("invalid private stack file (expected mode 0600)");
    let m = file.metadata().map_err(|_| invalid())?;
    if !m.is_file()
        // SAFETY: geteuid has no preconditions.
        || m.uid() != unsafe { libc::geteuid() }
        || m.nlink() != 1
        || m.mode() & 0o777 != 0o600
        || m.len() > limit
    {
        return Err(invalid());
    }
    let bytes = read_bounded(file, limit).map_err(|_| invalid())?;
    bytes.filter(|b| !b.is_empty()).ok_or_else(invalid)
}

/// As [`directory`], for the entry `name` of `parent`.
pub fn child_dir(parent: &File, name: &str, create: bool) -> Result<File> {
    if create {
        let failed = || other("cannot create stack CLI directory");
        let name = entry(name.as_ref()).map_err(|_| failed())?;
        // SAFETY: the name is terminated and parent remains open.
        let made = unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) };
        if made < 0 && io::Error::last_os_error().kind() != ErrorKind::AlreadyExists {
            return Err(failed());
        }
    }
    let dir = open_with(parent, name.as_ref(), libc::O_DIRECTORY)
        .map_err(|_| other("expected a private stack CLI directory"))?;
    let m = dir
        .metadata()
        .map_err(|_| other("cannot inspect stack CLI directory"))?;
    // SAFETY: geteuid has no preconditions.
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(other("expected stack CLI directory mode 0700"));
    }
    Ok(dir)
}

/// [`read_private`] of the entry `name` of `parent`.
pub fn read_at(parent: &File, name: &str, limit: u64) -> Result<Vec<u8>> {
    let file = open_at(parent, name.as_ref()).map_err(|_| other("missing stack CLI file"))?;
    read_private(file, limit)
}

/// The lock of an open directory, until it is dropped.
// Closing the last local descriptor is insufficient if a simultaneous
// fork inherited it, or the caller pinned a duplicate. Unlock on every exit.
pub struct DirectoryLock(File);

// new-copy: exception: hgl-ai#8214 deletes install's copy.
impl DirectoryLock {
    /// Alone. Refused at once while anybody else holds it.
    pub fn acquire(file: File) -> Result<Self> {
        file.try_lock()?;
        Ok(Self(file))
    }

    /// Beside others that only read. [`DirectoryLock::acquire`] is refused meanwhile.
    pub fn shared(file: File) -> Result<Self> {
        file.try_lock_shared()?;
        Ok(Self(file))
    }
}

impl std::ops::Deref for DirectoryLock {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::hub_process::OwnedDir;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A private directory, and the handle of it.
    fn private() -> (OwnedDir, File) {
        let root = OwnedDir::new("files").unwrap();
        mode(root.path(), 0o700);
        let dir = directory(root.path(), false).unwrap();
        (root, dir)
    }

    #[test]
    fn a_directory_is_made_private_and_no_other_is_taken() {
        let (root, parent) = private();
        let path = root.path().join("new");
        assert!(directory(&path, false).is_err());
        assert!(child_dir(&parent, "new", false).is_err());
        // The second time it is there.
        for _ in 0..2 {
            directory(&path, true).unwrap();
            child_dir(&parent, "new", true).unwrap();
            child_dir(&parent, "child", true).unwrap();
        }
        symlink(&path, root.path().join("link")).unwrap();
        fs::write(root.path().join("file"), "x").unwrap();
        for name in ["link", "file"] {
            assert!(directory(&root.path().join(name), true).is_err(), "{name}");
            assert!(child_dir(&parent, name, true).is_err(), "{name}");
        }
        // With these ends the system itself would follow the link.
        for end in ["link/", "link//", "link/.", "link/./"] {
            assert!(directory(&root.path().join(end), false).is_err(), "{end}");
            assert!(directory(&root.path().join(end), true).is_err(), "{end}");
        }
        directory(&root.path().join("new/"), false).unwrap();
        directory(&root.path().join("slash/"), true).unwrap();
        // What the link leads to is good until here.
        child_dir(&parent, "new", false).unwrap();
        mode(&path, 0o750);
        assert!(directory(&path, true).is_err());
        assert!(child_dir(&parent, "new", true).is_err());
    }

    #[test]
    fn an_entry_is_one_name_and_no_path() {
        let (root, parent) = private();
        let sub = child_dir(&parent, "sub", true).unwrap();
        for path in [root.path().join("file"), root.path().join("sub/file")] {
            fs::write(&path, "x").unwrap();
            mode(&path, 0o600);
        }
        let whole = root.path().join("file");
        for name in ["../file", "./file", "file/", whole.to_str().unwrap()] {
            let e = open_at(&sub, name.as_ref()).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::InvalidInput, "{name}");
            assert!(read_at(&sub, name, 9).is_err(), "{name}");
        }
        assert!(read_at(&parent, "sub/file", 9).is_err());
        assert_eq!(read_at(&sub, "file", 9).unwrap(), b"x");
        for name in ["", ".", "..", "../new", "a/../new", "new/", "a\0b"] {
            assert!(open_at(&sub, name.as_ref()).is_err(), "{name:?}");
            assert!(child_dir(&sub, name, false).is_err(), "{name:?}");
            assert!(child_dir(&sub, name, true).is_err(), "{name:?}");
        }
        assert!(!root.path().join("new").exists() && !root.path().join("sub/new").exists());
    }

    #[test]
    fn an_entry_is_opened_through_no_link_and_without_a_wait() {
        let (root, parent) = private();
        fs::write(root.path().join("file"), "text").unwrap();
        symlink("file", root.path().join("link")).unwrap();
        let pipe = CString::new(root.path().join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: mkfifo reads one live NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let open = |name: &str| open_at(&parent, name.as_ref());
        assert_eq!(io::read_to_string(open("file").unwrap()).unwrap(), "text");
        // A pipe with no writer would hold up an ordinary open.
        assert!(!open("pipe").unwrap().metadata().unwrap().is_file());
        let link = open("link").unwrap_err();
        assert_eq!(link.raw_os_error(), Some(libc::ELOOP));
        assert_eq!(open("gone").unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn a_read_has_a_limit_and_a_private_file_its_mode_and_one_name() {
        let (root, parent) = private();
        let path = root.path().join("file");
        fs::write(&path, "1234").unwrap();
        mode(&path, 0o600);
        let bounded = |limit| read_bounded(File::open(&path).unwrap(), limit).unwrap();
        assert_eq!(bounded(3), None);
        assert_eq!(bounded(4).unwrap(), b"1234");
        assert_eq!(bounded(u64::MAX).unwrap(), b"1234");
        assert_eq!(read_at(&parent, "file", 4).unwrap(), b"1234");
        assert!(read_at(&parent, "file", 3).is_err());
        assert!(read_at(&parent, "gone", 4).is_err());
        mode(&path, 0o640);
        assert!(read_at(&parent, "file", 4).is_err());
        mode(&path, 0o600);
        let second = root.path().join("second");
        fs::hard_link(&path, &second).unwrap();
        assert!(read_at(&parent, "file", 4).is_err());
        fs::remove_file(second).unwrap();
        fs::write(&path, "").unwrap();
        assert!(read_at(&parent, "file", 4).is_err());
    }

    #[test]
    fn readers_share_the_lock_and_a_writer_has_it_alone() {
        let (root, _) = private();
        let open = || directory(root.path(), false).unwrap();
        let readers = [(); 2].map(|()| DirectoryLock::shared(open()).unwrap());
        assert!(DirectoryLock::acquire(open()).is_err());
        drop(readers);
        let _writer = DirectoryLock::acquire(open()).unwrap();
        assert!(DirectoryLock::shared(open()).is_err());
    }

    #[test]
    fn unlock_while_an_inherited_description_is_still_open() -> Result<()> {
        let root = OwnedDir::new("locks")?;
        let open = || File::open(root.path());
        let guard = DirectoryLock::acquire(open()?)?;
        let inherited = guard.try_clone()?;
        assert!(DirectoryLock::acquire(open()?).is_err());
        drop(guard);
        let _again = DirectoryLock::acquire(open()?)?;
        drop(inherited);
        Ok(())
    }
}
