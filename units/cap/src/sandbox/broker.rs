//! Named Unix sockets for a run that asks for them, below one directory (hgl-ai#3463).
//!
//! A filter cannot read an address, and Landlock below ABI 9 does not restrict
//! connecting. So the filter hands each call that takes an address to this supervisor,
//! which makes the call itself on the run's own socket. It copies the address once and
//! pins the directory and the socket before it checks them. The run never makes such a
//! call, so changing the address, the path or the descriptor after the check has no
//! effect. A call that cannot be checked fails, and with the supervisor gone all do.
//!
//! A blocked call holds a thread and the data it sends here, outside the run's memory
//! limit, so `[cap] socket_calls` bounds how many are held at once (hgl-ai#3523).
//!
//! A `source` run has no sockets. Its supervisor serves `metadata` instead.
use super::{filter, metadata, root::Root};
use crate::settings::SocketCalls;
use rustix::fs::{CWD, FileType, Mode, OFlags, ResolveFlags, fstat, openat, openat2};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

// `_IOWR('!', 0, struct seccomp_notif)` and the two after it.
const RECEIVE: libc::Ioctl = 0xc050_2100_u32 as libc::Ioctl;
const SEND: libc::Ioctl = 0xc018_2101_u32 as libc::Ioctl;
const STILL_WAITING: libc::Ioctl = 0x4008_2102_u32 as libc::Ioctl;
// A pidfd of one thread, whose descriptors need not be its process's.
const PIDFD_THREAD: libc::c_int = libc::O_EXCL;

/// What the supervisor of a run does for it.
pub(super) enum Served {
    /// Named sockets below this directory.
    Sockets(Arc<Root>),
    /// Mode and times below these.
    Metadata(Vec<Root>),
}

pub(super) fn error(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

pub(super) fn checked(result: libc::c_long) -> io::Result<libc::c_long> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

fn owned(result: libc::c_long) -> io::Result<OwnedFd> {
    // SAFETY: the caller passes the result of a call that returns a new descriptor.
    checked(result).map(|fd| unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn pidfd(pid: u32, flags: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: the call takes two integers.
    owned(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, flags) })
}

/// One thread. Before Linux 6.9 only the first of a process can be named, so there a call
/// of another one fails.
pub(super) fn thread(pid: u32) -> io::Result<OwnedFd> {
    match pidfd(pid, PIDFD_THREAD) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => pidfd(pid, 0),
        other => other,
    }
}

pub(super) fn copy_fd(task: &OwnedFd, fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: the call takes a live descriptor and two integers.
    owned(unsafe { libc::syscall(libc::SYS_pidfd_getfd, task.as_raw_fd(), fd, 0) })
}

/// Refuse, before the command starts, a kernel on which every call would fail.
pub(crate) fn supported() -> io::Result<()> {
    match pidfd(std::process::id(), PIDFD_THREAD) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
            Err(io::Error::other("--sockets needs Linux 6.9 or later"))
        }
        other => other.map(drop),
    }
}

/// The calls refused because too many were held, and the setting that refused the last.
#[derive(Default)]
pub(super) struct Refused(Mutex<(u64, String)>);

impl Refused {
    fn add(&self, setting: String) {
        let mut said = self.0.lock().unwrap();
        *said = (said.0 + 1, setting);
    }

    pub(super) fn text(&self) -> Option<String> {
        let said = self.0.lock().unwrap();
        let (count, setting) = &*said;
        (*count > 0).then(|| {
            format!("{count} socket call(s) refused, too many were waiting at once: {setting}")
        })
    }
}

/// In the hidden step, before the command: install the filter that asks, and wait until
/// the supervisor holds its listener.
pub(super) fn ask(line: RawFd, asks: &[libc::sock_filter]) -> io::Result<()> {
    // SAFETY: the supervisor passed this descriptor for the step alone.
    let mut line = unsafe { UnixStream::from_raw_fd(line) };
    let listener = filter::install_listener(asks)?;
    let mut said = [0; 8];
    said[..4].copy_from_slice(&std::process::id().to_ne_bytes());
    said[4..].copy_from_slice(&listener.as_raw_fd().to_ne_bytes());
    line.write_all(&said)?;
    line.read_exact(&mut [0])
}

/// In the supervisor: serve the run whose step has the other end of `line`, until none of
/// its processes is left.
pub(super) fn serve(
    served: Arc<Served>,
    mut line: UnixStream,
    refused: Arc<Refused>,
) -> io::Result<()> {
    let run = move || -> io::Result<()> {
        let mut said = [0; 8];
        // The end of the line: the step did not get this far, and says why itself.
        line.read_exact(&mut said)?;
        let [pid, fd] = [0, 4].map(|at| u32::from_ne_bytes(said[at..at + 4].try_into().unwrap()));
        let listener = Arc::new(copy_fd(&pidfd(pid, 0)?, fd as RawFd)?);
        line.write_all(&[0])?;
        drop(line);
        let mut limit = SocketCalls::new(hgl_ai_kit::settings::default_path().ok());
        // Each call that is held has a clone.
        let held = Arc::new(());
        while let Some(call) = next(&listener)? {
            let root = match &*served {
                Served::Sockets(root) => root,
                // Such a call does not wait for anything, so it needs no thread or limit.
                Served::Metadata(roots) => {
                    let result = metadata::perform(&listener, roots, &call);
                    reply(&listener, &call, result);
                    continue;
                }
            };
            if !limit.allows(Arc::strong_count(&held) - 1) {
                refused.add(limit.text());
                reply(&listener, &call, Err(error(libc::EAGAIN)));
                continue;
            }
            let (from, root, slot) = (listener.clone(), root.clone(), held.clone());
            // A call may block, and the others must not wait for it.
            let started = std::thread::Builder::new()
                .stack_size(256 << 10)
                .spawn(move || {
                    let result = perform(&from, &root, &call);
                    // First, or the caller's next call could find its last one held.
                    drop(slot);
                    reply(&from, &call, result);
                });
            if started.is_err() {
                reply(&listener, &call, Err(error(libc::EAGAIN)));
            }
        }
        Ok(())
    };
    // An error here closes the listener or the line. The run's calls then fail.
    std::thread::Builder::new().spawn(run).map(drop)
}

fn next(listener: &OwnedFd) -> io::Result<Option<libc::seccomp_notif>> {
    loop {
        let mut ready = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live entry.
        let polled = checked(unsafe { libc::poll(&mut ready, 1, -1) }.into());
        if polled.is_ok() && ready.revents & libc::POLLIN == 0 {
            return Ok(None);
        }
        // SAFETY: the kernel wants the record zeroed, and fills it.
        let mut call: libc::seccomp_notif = unsafe { std::mem::zeroed() };
        let got = polled.and_then(|_| {
            // SAFETY: the record is live and has the size the request names.
            checked(unsafe { libc::ioctl(listener.as_raw_fd(), RECEIVE, &mut call) }.into())
        });
        match got.map_err(|e| (e.raw_os_error(), e)) {
            Ok(_) => return Ok(Some(call)),
            // Interrupted, or the caller was killed before its call was read.
            Err((Some(libc::EINTR | libc::ENOENT), _)) => {}
            Err((_, e)) => return Err(e),
        }
    }
}

fn reply(listener: &OwnedFd, call: &libc::seccomp_notif, result: io::Result<libc::c_long>) {
    let (val, error) = match result {
        Ok(val) => (val, 0),
        Err(e) => (0, -e.raw_os_error().unwrap_or(libc::EACCES)),
    };
    let answer = libc::seccomp_notif_resp {
        id: call.id,
        val,
        error,
        flags: 0,
    };
    // SAFETY: a live record. It fails only when the caller is gone.
    unsafe { libc::ioctl(listener.as_raw_fd(), SEND, &answer) };
}

/// The thread that waits for its call.
pub(super) struct Caller<'a> {
    pub pid: u32,
    pub task: OwnedFd,
    pub listener: &'a OwnedFd,
    pub id: u64,
}

impl Caller<'_> {
    /// Copy `len` bytes at `from`.
    pub fn read(&self, from: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0u8; len];
        let to = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: len,
        };
        let from = libc::iovec {
            iov_base: from as *mut libc::c_void,
            iov_len: len,
        };
        // SAFETY: writes only to `bytes`, which has room for `len`.
        let got = checked(unsafe {
            libc::process_vm_readv(self.pid as i32, &to, 1, &from, 1, 0) as libc::c_long
        })?;
        if got as usize != len {
            return Err(error(libc::EFAULT));
        }
        Ok(bytes)
    }

    /// What was read by the thread's number is its own only if it still waits.
    pub fn waits(&self) -> io::Result<()> {
        // SAFETY: reads one live integer.
        checked(unsafe { libc::ioctl(self.listener.as_raw_fd(), STILL_WAITING, &self.id) }.into())?;
        Ok(())
    }

    /// Copy the path at `from`, up to its end.
    pub fn path(&self, from: u64) -> io::Result<PathBuf> {
        // What follows a path can be unmapped, so no read goes past the end of a page.
        const PAGE: usize = 4096;
        let mut path = Vec::new();
        while path.len() < libc::PATH_MAX as usize {
            let at = from
                .checked_add(path.len() as u64)
                .ok_or_else(|| error(libc::EFAULT))?;
            // Nor past the longest path, its end included.
            let room = libc::PATH_MAX as usize - path.len();
            let part = self.read(at, room.min(PAGE - at as usize % PAGE))?;
            if let Some(end) = part.iter().position(|b| *b == 0) {
                path.extend(&part[..end]);
                return Ok(OsString::from_vec(path).into());
            }
            path.extend(part);
        }
        Err(error(libc::ENAMETOOLONG))
    }

    /// The caller's own descriptor that `path` starts with, and the rest of the path.
    pub fn descriptor(path: &Path) -> Option<(RawFd, &Path)> {
        ["/proc/self/fd", "/proc/thread-self/fd", "/dev/fd"]
            .iter()
            .find_map(|fds| {
                let mut rest = path.strip_prefix(fds).ok()?.components();
                let fd: RawFd = rest.next()?.as_os_str().to_str()?.parse().ok()?;
                Some((fd, rest.as_path()))
            })
    }

    /// The directory `dir`, pinned, as the caller would find it from its directory `at`.
    pub fn directory(&self, at: RawFd, dir: &Path) -> io::Result<File> {
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let cwd = || openat(CWD, format!("/proc/{}/cwd", self.pid), flags, Mode::empty());
        // Its own descriptors and working directory. By these names the supervisor would
        // find its own instead.
        let in_cwd = ["/proc/self/cwd", "/proc/thread-self/cwd"]
            .iter()
            .find_map(|name| dir.strip_prefix(name).ok());
        let (base, rest) = match (Self::descriptor(dir), in_cwd) {
            (Some((fd, rest)), _) => (Some(copy_fd(&self.task, fd)?), rest),
            (None, Some(rest)) => (Some(cwd()?), rest),
            (None, None) if dir.is_absolute() => (None, dir),
            (None, None) if at != libc::AT_FDCWD => (Some(copy_fd(&self.task, at)?), dir),
            (None, None) => (Some(cwd()?), dir),
        };
        let rest = if rest.as_os_str().is_empty() {
            Path::new(".")
        } else {
            rest
        };
        let base = base.as_ref().map_or(CWD, |fd| fd.as_fd());
        // Any other way to such a name, as through a link, is refused.
        let resolve = ResolveFlags::NO_MAGICLINKS;
        Ok(openat2(base, rest, flags, Mode::empty(), resolve)?.into())
    }

    fn umask(&self) -> io::Result<libc::mode_t> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.pid))?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("Umask:"))
            .and_then(|mask| libc::mode_t::from_str_radix(mask.trim(), 8).ok())
            .ok_or_else(|| error(libc::EACCES))
    }
}

fn option(socket: &OwnedFd, name: libc::c_int) -> io::Result<libc::c_int> {
    let (mut value, mut len) = (0, size_of::<libc::c_int>() as libc::socklen_t);
    let to = (&raw mut value).cast();
    // SAFETY: `value` has room for the integer.
    let got =
        unsafe { libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, name, to, &raw mut len) };
    checked(got.into())?;
    Ok(value)
}

fn has_name(socket: &OwnedFd) -> io::Result<bool> {
    // SAFETY: an address of zeros is a valid value.
    let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = size_of_val(&address) as libc::socklen_t;
    let to = (&raw mut address).cast();
    // SAFETY: `address` has room for `len` bytes.
    checked(unsafe { libc::getsockname(socket.as_raw_fd(), to, &raw mut len) }.into())?;
    Ok(len as usize > FAMILY)
}

/// Set an option that passes the sender's credentials. With it on, the kernel gives an
/// unnamed Unix socket an abstract name when it connects or sends, so only a socket that
/// has a name gets it. A socket never loses its name.
fn pass_credentials(
    caller: &Caller,
    socket: &OwnedFd,
    args: &[u64; 6],
) -> io::Result<libc::c_long> {
    const INT: usize = size_of::<libc::c_int>();
    if (args[4] as i32) < INT as i32 {
        return Err(error(libc::EINVAL));
    }
    let value = caller.read(args[3], INT)?;
    let on = value.iter().any(|b| *b != 0);
    if on && option(socket, libc::SO_DOMAIN)? == libc::AF_UNIX && !has_name(socket)? {
        return Err(error(libc::EACCES));
    }
    caller.waits()?;
    // SAFETY: `value` is a live copy of `INT` bytes.
    let done = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            args[1] as libc::c_int,
            args[2] as libc::c_int,
            value.as_ptr().cast(),
            INT as libc::socklen_t,
        )
    };
    checked(done.into())
}

const FAMILY: usize = size_of::<libc::sa_family_t>();

fn named(path: &[u8]) -> Vec<u8> {
    let mut address = (libc::AF_UNIX as libc::sa_family_t).to_ne_bytes().to_vec();
    address.extend(path);
    address.push(0);
    address
}

/// Check the call and make it. On a socket that is no Unix socket nothing is checked, but
/// the call is still made here: the run could put another socket in its place.
fn perform(
    listener: &OwnedFd,
    root: &Root,
    call: &libc::seccomp_notif,
) -> io::Result<libc::c_long> {
    let args = call.data.args;
    let nr = libc::c_long::from(call.data.nr);
    let caller = Caller {
        pid: call.pid,
        task: pidfd(call.pid, PIDFD_THREAD)?,
        listener,
        id: call.id,
    };
    let socket = copy_fd(&caller.task, args[0] as RawFd)?;
    if nr == libc::SYS_setsockopt {
        return pass_credentials(&caller, &socket, &args);
    }
    let sends = nr == libc::SYS_sendto;
    let [from, len] = if sends {
        [args[4], args[5]]
    } else {
        [args[1], args[2]]
    };
    let len = usize::try_from(len as i32)
        .ok()
        .filter(|len| *len <= size_of::<libc::sockaddr_storage>())
        .ok_or_else(|| error(libc::EINVAL))?;
    let mut address = caller.read(from, len)?;
    let unix = option(&socket, libc::SO_DOMAIN)? == libc::AF_UNIX
        && address.get(..FAMILY) == Some(&named(&[])[..FAMILY]);
    // Keep what the address names open until the call is made.
    let mut pinned = None;
    if unix {
        let path = address[FAMILY..].split(|b| *b == 0).next().unwrap_or(&[]);
        // No name, for which the kernel picks an abstract one, or an abstract name.
        let name = Path::new(std::ffi::OsStr::from_bytes(path))
            .file_name()
            .ok_or_else(|| error(libc::EACCES))?;
        let above = Path::new(std::ffi::OsStr::from_bytes(path)).parent();
        let dir = caller.directory(libc::AT_FDCWD, above.unwrap_or(Path::new("")))?;
        if !root.holds(&dir)? {
            return Err(error(libc::EACCES));
        }
        if nr == libc::SYS_bind {
            let mask = caller.umask()?;
            // This thread alone gets the directory and the mask.
            // SAFETY: the call takes one integer.
            checked(unsafe { libc::unshare(libc::CLONE_FS) }.into())?;
            rustix::process::fchdir(&dir)?;
            // SAFETY: the call takes one integer and cannot fail.
            unsafe { libc::umask(mask) };
            address = named(name.as_bytes());
        } else {
            let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let file = openat(&dir, name, flags, Mode::empty())?;
            if FileType::from_raw_mode(fstat(&file)?.st_mode) != FileType::Socket {
                return Err(error(libc::ECONNREFUSED));
            }
            address = named(format!("/proc/self/fd/{}", file.as_raw_fd()).as_bytes());
            pinned = Some(file);
        }
    }
    let data = if sends {
        // No socket takes more than this at once. A stream takes a part.
        let room = option(&socket, libc::SO_SNDBUF)? as usize;
        let len = args[2] as usize;
        if len > room && option(&socket, libc::SO_TYPE)? != libc::SOCK_STREAM {
            return Err(error(libc::EMSGSIZE));
        }
        caller.read(args[1], len.min(room))?
    } else {
        Vec::new()
    };
    caller.waits()?;
    let (fd, to) = (socket.as_raw_fd(), address.as_ptr().cast());
    let len = address.len() as libc::socklen_t;
    // SAFETY: the descriptor, the address and the data are live copies.
    let done = checked(unsafe {
        match nr {
            libc::SYS_bind => libc::bind(fd, to, len).into(),
            libc::SYS_connect => libc::connect(fd, to, len).into(),
            libc::SYS_sendto => {
                let flags = args[3] as libc::c_int | libc::MSG_NOSIGNAL;
                libc::sendto(fd, data.as_ptr().cast(), data.len(), flags, to, len) as libc::c_long
            }
            _ => return Err(error(libc::EACCES)),
        }
    });
    drop(pinned);
    done
}
