//! Mode and times for a `source` run, below its own directories (hgl-ai#3573).
//!
//! Landlock does not restrict changing them, and a filter cannot see which file a call
//! names. So the filter hands each such call to the supervisor, as for named sockets
//! (`broker`). It copies the arguments once, pins the file, checks that it is below a
//! directory the run may write, and changes the pinned file itself.
use super::{
    broker::{Caller, checked, copy_fd, error, thread},
    root::Root,
};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, fstat, openat, readlinkat, statat};
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Linux 6.6. The number is that of every architecture.
pub(super) const FCHMODAT2: libc::c_long = 452;
const PIN: OFlags = OFlags::PATH.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

enum Change {
    Mode(libc::mode_t),
    /// The two times as the caller gave them, or none for now.
    Times(Option<Vec<u8>>),
}

fn denied() -> io::Error {
    error(libc::EPERM)
}

/// A directory that cannot be checked is not one of the run's.
fn holds(roots: &[Root], dir: &File) -> bool {
    roots.iter().any(|root| root.holds(dir).unwrap_or(false))
}

fn is(file: &File, kind: FileType) -> io::Result<bool> {
    Ok(FileType::from_raw_mode(fstat(file)?.st_mode) == kind)
}

/// Whether the path ends as only a directory's can. `Path` itself leaves that out.
fn slash(path: &Path) -> bool {
    let text = path.as_os_str().as_bytes();
    text.ends_with(b"/") || text.ends_with(b"/.")
}

/// The file `path` names for the caller, from its directory `at`.
fn named(caller: &Caller, roots: &[Root], at: RawFd, path: &Path) -> io::Result<File> {
    let (file, parent) = match path.file_name() {
        Some(name) if !path.as_os_str().as_bytes().ends_with(b"/.") => {
            let dir = caller.directory(at, path.parent().unwrap_or(Path::new("")))?;
            let file = File::from(openat(&dir, name, PIN, Mode::empty())?);
            if !slash(path) || is(&file, FileType::Directory)? {
                (file, Some(dir))
            } else {
                // The slash follows a link. Another file is an error.
                (caller.directory(at, path)?, None)
            }
        }
        // `.`, `/` or a path that ends in `/.` or `..`.
        _ => (caller.directory(at, path)?, None),
    };
    // By the parent first: the mode of a directory can hide what is above it.
    if parent.is_some_and(|dir| holds(roots, &dir))
        || is(&file, FileType::Directory)? && holds(roots, &file)
    {
        return Ok(file);
    }
    Err(denied())
}

/// A file the caller has open. Only a directory knows what is above it, so another file
/// must still have the name the kernel gives for it, in a directory of the run.
fn open(roots: &[Root], fd: OwnedFd) -> io::Result<File> {
    let file = File::from(fd);
    if is(&file, FileType::Directory)? && holds(roots, &file) {
        return Ok(file);
    }
    let name = readlinkat(CWD, own(&file), Vec::new())?;
    let path = PathBuf::from(OsString::from_vec(name.into_bytes()));
    let (Some(dir), Some(name), true) = (path.parent(), path.file_name(), path.is_absolute())
    else {
        return Err(denied());
    };
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let dir = File::from(openat(CWD, dir, flags, Mode::empty()).map_err(|_| denied())?);
    let there = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| denied())?;
    let here = fstat(&file)?;
    if (there.st_dev, there.st_ino) == (here.st_dev, here.st_ino) && holds(roots, &dir) {
        return Ok(file);
    }
    Err(denied())
}

/// The name by which this process reaches a file it has open, even with `O_PATH`.
fn own(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}

/// Check the call and make it.
pub(super) fn perform(
    listener: &OwnedFd,
    roots: &[Root],
    call: &libc::seccomp_notif,
) -> io::Result<libc::c_long> {
    let args = call.data.args;
    let caller = Caller {
        pid: call.pid,
        task: thread(call.pid)?,
        listener,
        id: call.id,
    };
    let mode = |n: usize| Change::Mode(args[n] as libc::mode_t);
    // The descriptor, the address of the path, the flags and what to change.
    let (at, path, flags, change) = match libc::c_long::from(call.data.nr) {
        #[cfg(target_arch = "x86_64")]
        libc::SYS_chmod => (libc::AT_FDCWD, Some(args[0]), 0, mode(1)),
        libc::SYS_fchmod => (args[0] as RawFd, None, 0, mode(1)),
        libc::SYS_fchmodat => (args[0] as RawFd, Some(args[1]), 0, mode(2)),
        FCHMODAT2 => (args[0] as RawFd, Some(args[1]), args[3] as i32, mode(2)),
        libc::SYS_utimensat => {
            let times = match args[2] {
                0 => None,
                from => Some(caller.read(from, 2 * size_of::<libc::timespec>())?),
            };
            let path = (args[1] != 0).then_some(args[1]);
            let flags = args[3] as i32;
            (args[0] as RawFd, path, flags, Change::Times(times))
        }
        _ => return Err(denied()),
    };
    if flags & !(libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH) != 0 {
        return Err(error(libc::EINVAL));
    }
    let path = path.map(|from| caller.path(from)).transpose()?;
    let nofollow = flags & libc::AT_SYMLINK_NOFOLLOW != 0;
    let file = match path {
        Some(path) if !path.as_os_str().is_empty() => match Caller::descriptor(&path) {
            // The C library changes a pinned file by this name.
            Some((fd, rest)) if rest.as_os_str().is_empty() && (!nofollow || slash(&path)) => {
                let file = open(roots, copy_fd(&caller.task, fd)?)?;
                if slash(&path) && !is(&file, FileType::Directory)? {
                    return Err(error(libc::ENOTDIR));
                }
                file
            }
            _ => named(&caller, roots, at, &path)?,
        },
        Some(_) if flags & libc::AT_EMPTY_PATH == 0 => return Err(error(libc::ENOENT)),
        _ if at == libc::AT_FDCWD => named(&caller, roots, at, Path::new("."))?,
        _ => open(roots, copy_fd(&caller.task, at)?)?,
    };
    let link = is(&file, FileType::Symlink)?;
    // Where the link leads was not checked.
    if link && !nofollow {
        return Err(denied());
    }
    caller.waits()?;
    match change {
        Change::Mode(_) if link => Err(error(libc::EOPNOTSUPP)),
        Change::Mode(mode) => {
            let name = CString::new(own(&file))?;
            // SAFETY: a live string. The name leads to the pinned file.
            checked(unsafe { libc::chmod(name.as_ptr(), mode) }.into())
        }
        Change::Times(times) => {
            let times = times.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
            // SAFETY: a live string, and room for two times or null. The kernel copies them.
            checked(unsafe {
                libc::syscall(
                    libc::SYS_utimensat,
                    file.as_raw_fd(),
                    c"".as_ptr(),
                    times,
                    libc::AT_EMPTY_PATH,
                )
            })
        }
    }
}
