//! Directory-handle cleanup adapted from tree's confined removal (#863).
//! Keep the bounded traversal and owner permission repair. Tester has no
//! container ownership fallback, so propagate failures for closure replay.
use rustix::fs::{AtFlags, FileType, Mode, OFlags, open, renameat, statat, unlinkat};
use rustix::io::{Errno, Result};
use std::{
    ffi::{CStr, CString, OsStr},
    os::{
        fd::{AsFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

const REMOVE_OPEN: usize = 32;

/// Remove `root` whole. One that is missing is no failure.
pub(crate) fn task(root: &Path) -> Result<()> {
    task_except(root, &[])
}

/// Remove what is in `root`, but for the entries `keep`. Without any of them
/// `root` goes too.
pub(super) fn task_except(root: &Path, keep: &[String]) -> Result<()> {
    let parent = open(
        root.parent().unwrap(),
        OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    remove(&parent, root.file_name().unwrap(), keep)
}

/// Give its owner back the rights on `dir`, as its removal would.
pub(super) fn open_up(dir: &Path) -> Result<()> {
    let parent = open(
        dir.parent().unwrap(),
        OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let name = CString::new(dir.file_name().unwrap().as_bytes()).map_err(|_| Errno::INVAL)?;
    let st = statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(st.st_mode) == FileType::Directory {
        open_owned(&parent, &name, &st)?;
    }
    Ok(())
}

/// The primary checkout and runs directory belong to tree. Never chmod
/// or delete either one, or follow a symlink in place of either.
pub(super) fn legacy(primary: &Path, ids: &[String]) -> Result<()> {
    let runs = match open(
        primary,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .and_then(|dir| open_subdir(&dir, c"runs"))
    {
        Err(Errno::NOENT) => return Ok(()),
        other => other?,
    };
    for id in ids {
        remove(&runs, OsStr::new(id), &[])?;
    }
    Ok(())
}

fn remove(parent: &impl AsFd, name: &OsStr, keep: &[String]) -> Result<()> {
    let name = CString::new(name.as_bytes()).map_err(|_| Errno::INVAL)?;
    let st = match statat(parent, &name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => return Ok(()),
        other => other?,
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return unlinkat(parent, &name, AtFlags::empty());
    }
    let top = open_owned(parent, &name, &st)?;
    let mut moved = 0;
    loop {
        let mut names = dir_names(&top)?;
        let all = names.len();
        names.retain(|n| !keep.iter().any(|k| k.as_bytes() == n.to_bytes()));
        if names.is_empty() {
            if all > 0 {
                return Ok(());
            }
            break;
        }
        for child in names {
            clear(&top, &top, &child, 1, &mut moved)?;
        }
    }
    unlinkat(parent, &name, AtFlags::REMOVEDIR)
}

fn open_subdir(dir: &impl AsFd, name: &CStr) -> Result<OwnedFd> {
    use rustix::fs::openat;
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
fn open_owned(dir: &impl AsFd, name: &CStr, st: &rustix::fs::Stat) -> Result<OwnedFd> {
    use rustix::fs::{fchmod, fstat};
    let fd = match open_subdir(dir, name) {
        Err(Errno::ACCESS) => {
            grant_unopenable(dir, name, st)?;
            let fd = open_subdir(dir, name)?;
            if !same_inode(&fstat(&fd)?, st) {
                return Err(Errno::ACCESS);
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
fn grant_unopenable(dir: &impl AsFd, name: &CStr, st: &rustix::fs::Stat) -> Result<()> {
    use rustix::fs::{chmod, fstat, openat};
    use std::os::fd::AsRawFd as _;
    let path = openat(
        dir,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if !same_inode(&fstat(&path)?, st) {
        return Err(Errno::ACCESS);
    }
    // The handle's magic link names exactly the inode it holds.
    chmod(
        format!("/proc/self/fd/{}", path.as_raw_fd()).as_str(),
        owner_rwx(st.st_mode),
    )
}

#[cfg(not(target_os = "linux"))]
fn grant_unopenable(_dir: &impl AsFd, _name: &CStr, _st: &rustix::fs::Stat) -> Result<()> {
    Err(Errno::ACCESS)
}

fn dir_names(dir: &impl AsFd) -> Result<Vec<CString>> {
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
fn clear(top: &OwnedFd, dir: &OwnedFd, name: &CStr, depth: usize, moved: &mut usize) -> Result<()> {
    let st = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return unlinkat(dir, name, AtFlags::empty());
    }
    let sub = open_owned(dir, name, &st)?;
    if depth >= REMOVE_OPEN {
        drop(sub);
        loop {
            *moved += 1;
            let to = CString::new(format!(".hgl-ai-removing-{moved}")).unwrap();
            match renameat(dir, name, top, &to) {
                Err(Errno::EXIST | Errno::NOTEMPTY | Errno::NOTDIR) => continue,
                result => return result,
            }
        }
    }
    for child in dir_names(&sub)? {
        clear(top, &sub, &child, depth + 1, moved)?;
    }
    unlinkat(dir, name, AtFlags::REMOVEDIR)
}
