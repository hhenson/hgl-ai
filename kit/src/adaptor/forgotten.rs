//! Forgotten marks are accessed relative to directories opened without following links.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

fn open_at(at: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: name is NUL-terminated, at stays open, and the mode is supplied for O_CREAT.
    let fd = unsafe {
        libc::openat(
            at,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor owned by this caller.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn directory(at: RawFd, name: &CStr, create: bool) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH | libc::O_DIRECTORY;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::O_RDONLY | libc::O_DIRECTORY;
    match open_at(at, name, flags) {
        Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
            // SAFETY: name is NUL-terminated and at stays open.
            if unsafe { libc::mkdirat(at, name.as_ptr(), 0o700) } < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
            open_at(at, name, flags)
        }
        result => result,
    }
}

/// Open the directory that holds forgotten marks, optionally creating its two components.
pub fn open_dir(login: &Path, create: bool) -> io::Result<OwnedFd> {
    let login = CString::new(login.as_os_str().as_bytes())?;
    let login = directory(libc::AT_FDCWD, &login, false)?;
    let sessions = directory(login.as_raw_fd(), c"sessions", create)?;
    directory(sessions.as_raw_fd(), c".forgotten", create)
}

/// Open a regular mark for reading or appending without following its final component.
pub fn open_mark(dir: &OwnedFd, key: &str, append: bool) -> io::Result<File> {
    let key = CString::new(key)?;
    let flags = if append {
        libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND
    } else {
        libc::O_RDONLY
    };
    let file = File::from(open_at(dir.as_raw_fd(), &key, flags | libc::O_NONBLOCK)?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("invalid forgotten mark"));
    }
    Ok(file)
}
