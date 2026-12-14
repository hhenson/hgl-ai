//! Exit notifications for scripted children and their descendants.
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

#[cfg(target_os = "linux")]
fn exit_event(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open returns a fresh descriptor on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: transfer ownership once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

#[cfg(target_os = "macos")]
fn exit_event(pid: u32) -> io::Result<OwnedFd> {
    // SAFETY: kqueue has no arguments and returns a fresh descriptor.
    let fd = unsafe { libc::kqueue() };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: transfer ownership once.
    let queue = unsafe { OwnedFd::from_raw_fd(fd) };
    let event = libc::kevent {
        ident: pid as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: one initialized change and no output buffer.
    if unsafe { libc::kevent(fd, &event, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(queue)
}

/// Register before releasing a child that may exit immediately.
pub struct Exit(OwnedFd);

// Let a test wait for output and early exit together, without reaping the child.
impl AsFd for Exit {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Exit {
    pub fn listen(pid: u32) -> io::Result<Self> {
        exit_event(pid).map(Self)
    }

    /// Block on the kernel event without taking over reaping from the parent.
    pub fn wait(self) {
        let mut event = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: one initialized event with the descriptor held through the wait.
            let n = unsafe { libc::poll(&mut event, 1, -1) };
            if n == 1 {
                assert_eq!(event.revents & libc::POLLNVAL, 0);
                return;
            }
            let error = io::Error::last_os_error();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted, "{error}");
        }
    }
}
