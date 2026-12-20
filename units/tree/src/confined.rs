//! Confined removal from v2 seatbelt.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
/// Directory levels `remove_at_detailed` holds open at once.
pub const REMOVE_OPEN: usize = 32;

/// A failed confined removal, with its path relative to the requested root and owner.
#[derive(Debug)]
pub struct RemoveError {
    pub errno: rustix::io::Errno,
    pub path: PathBuf,
    pub uid: u32,
    /// The denial was in the requested root's parent, not at `path` inside the root.
    pub parent: bool,
}

impl RemoveError {
    fn at(errno: rustix::io::Errno, path: PathBuf, uid: u32) -> Self {
        Self {
            errno,
            path,
            uid,
            parent: false,
        }
    }

    fn in_dir(errno: rustix::io::Errno, path: PathBuf, dir: &impl std::os::fd::AsFd) -> Self {
        let uid = rustix::fs::fstat(dir)
            .map(|st| st.st_uid)
            .unwrap_or(u32::MAX);
        Self::at(errno, path, uid)
    }

    fn in_parent(errno: rustix::io::Errno, dir: &impl std::os::fd::AsFd) -> Self {
        let mut error = Self::in_dir(errno, PathBuf::new(), dir);
        error.parent = true;
        error
    }
}

impl std::fmt::Display for RemoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (uid {})", self.errno, self.uid)
    }
}

impl std::error::Error for RemoveError {}

/// Remove `name` in `dir` and everything below it, through directory handles only:
/// no path is resolved, no link followed, so nothing outside `dir` is reached. Any
/// depth is removed (hgl-ai#863): a directory [`REMOVE_OPEN`] levels down is moved up
/// into `name` and removed on a later pass, so the handles held stay bounded. A
/// directory its owner cannot list, enter or change gets those rights first
/// (hgl-ai#863 review 5914): the remover owns what it removes. One that cannot be
/// opened at all (mode 0000) is changed only where the change binds to its inode
/// (Linux); elsewhere its removal fails with `EACCES`.
pub fn remove_at_detailed(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
) -> Result<(), RemoveError> {
    use rustix::fs::{AtFlags, FileType, statat, unlinkat};
    let path = PathBuf::new();
    let st =
        statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| RemoveError::in_parent(e, dir))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return unlinkat(dir, name, AtFlags::empty()).map_err(|e| RemoveError::in_parent(e, dir));
    }
    let top =
        open_owned(dir, name, &st).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))?;
    let mut moved = 0usize;
    loop {
        let names = dir_names(&top).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))?;
        if names.is_empty() {
            break;
        }
        for n in names {
            clear(&top, &top, &n, 1, &mut moved, &path)?;
        }
    }
    unlinkat(dir, name, AtFlags::REMOVEDIR).map_err(|e| RemoveError::in_parent(e, dir))
}

fn open_subdir(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, openat};
    openat(
        dir,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// The mode `mode` with its owner able to list, enter and change the directory.
fn owner_rwx(mode: rustix::fs::RawMode) -> rustix::fs::Mode {
    rustix::fs::Mode::from_raw_mode(mode & 0o7777) | rustix::fs::Mode::RWXU
}

/// Open directory `name` in `dir` (`st` from a no-follow stat) with its owner able to
/// list, enter and change it, as removing its entries needs. Rights are only added,
/// and only to that directory (hgl-ai#863 review 5945): through the open handle, or,
/// when it cannot be opened, through [`grant_unopenable`].
fn open_owned(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
    st: &rustix::fs::Stat,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{fchmod, fstat};
    let fd = match open_subdir(dir, name) {
        Err(rustix::io::Errno::ACCESS) => {
            grant_unopenable(dir, name, st)?;
            let fd = open_subdir(dir, name)?;
            if !same_inode(&fstat(&fd)?, st) {
                return Err(rustix::io::Errno::ACCESS);
            }
            fd
        }
        r => r?,
    };
    let now = fstat(&fd)?;
    if now.st_mode & 0o700 != 0o700 {
        fchmod(&fd, owner_rwx(now.st_mode))?;
    }
    Ok(fd)
}

fn same_inode(a: &rustix::fs::Stat, b: &rustix::fs::Stat) -> bool {
    (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
}

/// Give its owner rights on directory `name` in `dir`, which cannot be opened, only if
/// it is still the directory `st` describes. Linux binds the change to that inode
/// through an `O_PATH` handle (no link followed, no rights needed to open it). Where
/// no such handle exists the removal fails closed.
#[cfg(target_os = "linux")]
fn grant_unopenable(
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
    st: &rustix::fs::Stat,
) -> rustix::io::Result<()> {
    use rustix::fs::{Mode, OFlags, chmod, fstat, openat};
    use std::os::fd::AsRawFd as _;
    let path = openat(
        dir,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if !same_inode(&fstat(&path)?, st) {
        return Err(rustix::io::Errno::ACCESS);
    }
    // The handle's magic link names exactly the inode it holds.
    chmod(
        format!("/proc/self/fd/{}", path.as_raw_fd()).as_str(),
        owner_rwx(st.st_mode),
    )
}

#[cfg(not(target_os = "linux"))]
fn grant_unopenable(
    _dir: &impl std::os::fd::AsFd,
    _name: &std::ffi::CStr,
    _st: &rustix::fs::Stat,
) -> rustix::io::Result<()> {
    Err(rustix::io::Errno::ACCESS)
}

fn dir_names(dir: &impl std::os::fd::AsFd) -> rustix::io::Result<Vec<std::ffi::CString>> {
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        let n = entry.file_name();
        if n != c"." && n != c".." {
            names.push(n.to_owned());
        }
    }
    Ok(names)
}

/// Remove `name` in `dir`, `depth` levels below `top`. A directory at
/// [`REMOVE_OPEN`] levels is moved into `top` instead, for the next pass.
fn clear(
    top: &std::os::fd::OwnedFd,
    dir: &impl std::os::fd::AsFd,
    name: &std::ffi::CStr,
    depth: usize,
    moved: &mut usize,
    parent: &Path,
) -> Result<(), RemoveError> {
    use rustix::fs::{AtFlags, FileType, renameat, statat, unlinkat};
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt as _;
    let path = parent.join(OsStr::from_bytes(name.to_bytes()));
    let st = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| RemoveError::in_dir(e, parent.to_path_buf(), dir))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return unlinkat(dir, name, AtFlags::empty())
            .map_err(|e| RemoveError::in_dir(e, parent.to_path_buf(), dir));
    }
    // Moving a directory to another parent can need write access to it, too.
    let sub =
        open_owned(dir, name, &st).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))?;
    if depth >= REMOVE_OPEN {
        drop(sub);
        loop {
            *moved += 1;
            let to = std::ffi::CString::new(format!(".hgl-ai-removing-{moved}"))
                .expect("no NUL in a generated name");
            match renameat(dir, name, top, &to) {
                // The name is an entry still to be removed: take the next.
                Err(Errno::EXIST | Errno::NOTEMPTY | Errno::NOTDIR) => continue,
                Err(e) => {
                    return Err(rename_error(e, parent, dir, &path, &st, top));
                }
                Ok(()) => return Ok(()),
            }
        }
    }
    for n in dir_names(&sub).map_err(|e| RemoveError::at(e, path.clone(), st.st_uid))? {
        clear(top, &sub, &n, depth + 1, moved, &path)?;
    }
    unlinkat(dir, name, AtFlags::REMOVEDIR)
        .map_err(|e| RemoveError::in_dir(e, parent.to_path_buf(), dir))
}

fn rename_error(
    errno: rustix::io::Errno,
    parent: &Path,
    dir: &impl std::os::fd::AsFd,
    path: &Path,
    child: &rustix::fs::Stat,
    top: &std::os::fd::OwnedFd,
) -> RemoveError {
    let euid = unsafe { libc::geteuid() };
    let dir_uid = rustix::fs::fstat(dir)
        .map(|st| st.st_uid)
        .unwrap_or(u32::MAX);
    if dir_uid != euid {
        return RemoveError::at(errno, parent.to_path_buf(), dir_uid);
    }
    if child.st_uid != euid {
        return RemoveError::at(errno, path.to_path_buf(), child.st_uid);
    }
    let top_uid = rustix::fs::fstat(top)
        .map(|st| st.st_uid)
        .unwrap_or(u32::MAX);
    if top_uid != euid {
        return RemoveError::at(errno, PathBuf::new(), top_uid);
    }
    RemoveError::at(errno, parent.to_path_buf(), dir_uid)
}
