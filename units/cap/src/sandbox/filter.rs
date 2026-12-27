//! Refuse named Unix sockets (hgl-ai#3001). Landlock below ABI 9 does not restrict
//! connecting to one, so a run could ask the user's systemd, or any other daemon of the
//! login, to start a process outside the sandbox and the cap. A filter cannot see a
//! socket's path, so every one is refused until hgl-ai#3096, unless the run asks for
//! sockets below one directory: `broker` then makes each call that names one. The
//! `source` profile has no socket of any family, and so no network (hgl-ai#3097).
//!
//! Landlock does not restrict changing a file's metadata either. In `source`, `metadata`
//! makes each change of mode or times, and every other change is refused (hgl-ai#3573).
//!
//! Each refusal is an error to the caller, never a signal. Connected stream pairs stay.
//! A datagram pair does not: either end can still send to any named datagram socket.
use std::io;
use std::os::fd::{FromRawFd, OwnedFd};

/// What sockets a run may make.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Sockets {
    /// The network's, and connected pairs.
    Network,
    /// Those, and named ones below the directory that `broker` serves.
    Asked,
    /// None, of any family, and no change of metadata but those `metadata` makes.
    None,
}

const AF_UNIX: u32 = libc::AF_UNIX as u32;
const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
const DENIED: u32 = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
// What a kernel that has io_uring turned off answers. Its users then go on without it.
const NO_RING: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
const NOT_ALLOWED: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
const NO_IOCTL: u32 = libc::SECCOMP_RET_ERRNO | libc::ENOTTY as u32;
const NO_CALL: u32 = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;

// The system calls that a filter looks at, by the number each call form gives them.
struct Calls {
    socket: u32,
    socketpair: u32,
    io_uring_setup: u32,
    seccomp: u32,
    bind: u32,
    connect: u32,
    sendto: u32,
    sendmsg: u32,
    sendmmsg: u32,
    setsockopt: u32,
    // The 32-bit call that takes its arguments from memory, where a filter cannot look.
    socketcall: Option<u32>,
    ioctl: u32,
    // Those that change metadata and that the supervisor does not make.
    metadata: &'static [libc::c_long],
}

/// The native calls that `metadata` makes for a `source` run.
const CHANGES: &[libc::c_long] = &[
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chmod,
    libc::SYS_fchmod,
    libc::SYS_fchmodat,
    super::metadata::FCHMODAT2,
    libc::SYS_utimensat,
];

/// What `source` may ask of an open file: about terminals and pipes, and close at exec.
/// Others change a file's flags or attributes, and each filesystem has its own.
const IOCTLS: [u32; 8] = [
    0x5401,      // TCGETS
    0x802c_542a, // TCGETS2
    0x540f,      // TIOCGPGRP
    0x5413,      // TIOCGWINSZ
    0x541b,      // FIONREAD
    0x5421,      // FIONBIO
    0x5450,      // FIONCLEX
    0x5451,      // FIOCLEX
];

const NATIVE: Calls = Calls {
    socket: libc::SYS_socket as u32,
    socketpair: libc::SYS_socketpair as u32,
    io_uring_setup: libc::SYS_io_uring_setup as u32,
    seccomp: libc::SYS_seccomp as u32,
    bind: libc::SYS_bind as u32,
    connect: libc::SYS_connect as u32,
    sendto: libc::SYS_sendto as u32,
    sendmsg: libc::SYS_sendmsg as u32,
    sendmmsg: libc::SYS_sendmmsg as u32,
    setsockopt: libc::SYS_setsockopt as u32,
    socketcall: None,
    ioctl: libc::SYS_ioctl as u32,
    metadata: &[
        #[cfg(target_arch = "x86_64")]
        libc::SYS_chown,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_lchown,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_utime,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_utimes,
        #[cfg(target_arch = "x86_64")]
        libc::SYS_futimesat,
        libc::SYS_fchown,
        libc::SYS_fchownat,
        libc::SYS_setxattr,
        libc::SYS_lsetxattr,
        libc::SYS_fsetxattr,
        libc::SYS_removexattr,
        libc::SYS_lremovexattr,
        libc::SYS_fremovexattr,
        463, // setxattrat
        466, // removexattrat
        469, // file_setattr
    ],
};

#[cfg(target_arch = "x86_64")]
const ARCH: Option<u32> = Some(0xc000_003e);
#[cfg(target_arch = "aarch64")]
const ARCH: Option<u32> = Some(0xc000_00b7);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const ARCH: Option<u32> = None;

// A 64-bit x86 process can make 32-bit calls too. Elsewhere other forms are refused whole.
#[cfg(target_arch = "x86_64")]
const COMPAT: Option<(u32, Calls)> = Some((
    0x4000_0003,
    Calls {
        socket: 359,
        socketpair: 360,
        io_uring_setup: 425,
        seccomp: 354,
        bind: 361,
        connect: 362,
        sendto: 369,
        sendmsg: 370,
        sendmmsg: 345,
        setsockopt: 366,
        socketcall: Some(102),
        ioctl: 54,
        // Changes of mode and times too: the supervisor makes the native calls only.
        // chmod, fchmod, fchmodat, fchmodat2; utime, utimes, futimesat, utimensat and its
        // 64-bit form; lchown, fchown, chown, those three with 32 bits, fchownat; setxattr
        // and removexattr, each with its l and f forms; and the last three as above.
        metadata: &[
            15, 94, 306, 452, 30, 271, 299, 320, 412, 16, 95, 182, 198, 207, 212, 298, 226, 227,
            228, 235, 236, 237, 463, 466, 469,
        ],
    },
));
#[cfg(not(target_arch = "x86_64"))]
const COMPAT: Option<(u32, Calls)> = None;

const fn op(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}
const fn load(offset: usize) -> libc::sock_filter {
    op(
        libc::BPF_LD | libc::BPF_W | libc::BPF_ABS,
        offset as u32,
        0,
        0,
    )
}
const fn ret(value: u32) -> libc::sock_filter {
    op(libc::BPF_RET | libc::BPF_K, value, 0, 0)
}
// Go on when equal, else skip `other` instructions.
const fn equal(value: u32, other: u8) -> libc::sock_filter {
    op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, value, 0, other)
}
// The low half of an argument; the kernel ignores the rest of an `int`. Little-endian.
const fn arg(n: usize) -> libc::sock_filter {
    load(std::mem::offset_of!(libc::seccomp_data, args) + 8 * n)
}

/// The option that passes a pidfd of the sender. The number is that of both architectures.
const SO_PASSPIDFD: libc::c_int = 76;

/// Give `answer` to a call that sets an option for which the kernel names an unnamed
/// Unix socket itself. Any other call goes on to the next instruction.
fn passing(setsockopt: u32, answer: u32) -> [libc::sock_filter; 9] {
    [
        equal(setsockopt, 8),
        arg(1),
        equal(libc::SOL_SOCKET as u32, 5),
        arg(2),
        equal(libc::SO_PASSCRED as u32, 1),
        ret(answer),
        equal(SO_PASSPIDFD as u32, 1),
        ret(answer),
        ret(ALLOW),
    ]
}

/// Refuse a listener of the run's own, which could answer in place of the supervisor's.
/// A call that is not `seccomp` goes on to the next instruction.
fn no_listener(seccomp: u32) -> [libc::sock_filter; 5] {
    let flag = libc::SECCOMP_FILTER_FLAG_NEW_LISTENER as u32;
    [
        equal(seccomp, 4),
        arg(1),
        op(libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K, flag, 0, 1),
        ret(DENIED),
        ret(ALLOW),
    ]
}

fn calls(form: &Calls, allow: Sockets) -> Vec<libc::sock_filter> {
    let mut f = vec![load(std::mem::offset_of!(libc::seccomp_data, nr))];
    if cfg!(target_arch = "x86_64") {
        // The x32 form: native calls with this bit in the number.
        let x32 = op(
            libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K,
            0x4000_0000,
            0,
            1,
        );
        f.extend([x32, ret(NO_CALL)]);
    }
    f.extend([equal(form.io_uring_setup, 1), ret(NO_RING)]);
    if let Some(nr) = form.socketcall {
        f.extend([equal(nr, 1), ret(DENIED)]);
    }
    if allow == Sockets::None {
        for nr in [form.socket, form.socketpair] {
            f.extend([equal(nr, 1), ret(DENIED)]);
        }
        for nr in form.metadata {
            f.extend([equal(*nr as u32, 1), ret(NOT_ALLOWED)]);
        }
        f.extend(no_listener(form.seccomp));
        f.extend([equal(form.ioctl, 2 * IOCTLS.len() as u8 + 2), arg(1)]);
        for request in IOCTLS {
            f.extend([equal(request, 1), ret(ALLOW)]);
        }
        f.extend([ret(NO_IOCTL), ret(ALLOW)]);
        return f;
    }
    if allow == Sockets::Asked {
        // The address is in memory, behind another pointer. These would have to be made
        // by the supervisor whole, for every socket, to check it.
        for nr in [form.sendmsg, form.sendmmsg] {
            f.extend([equal(nr, 1), ret(DENIED)]);
        }
        f.extend(no_listener(form.seccomp));
        if form.socket == NATIVE.socket {
            f.push(ret(ALLOW));
            return f;
        }
        // The supervisor serves the native calls only.
        for nr in [form.bind, form.connect, form.sendto] {
            f.extend([equal(nr, 1), ret(DENIED)]);
        }
        f.extend(passing(form.setsockopt, DENIED));
    }
    f.extend([
        equal(form.socket, 4),
        arg(0),
        equal(AF_UNIX, 1),
        ret(DENIED),
        ret(ALLOW),
    ]);
    // The type without its flags.
    let kind = op(libc::BPF_ALU | libc::BPF_AND | libc::BPF_K, 0xf, 0, 0);
    f.extend([
        equal(form.socketpair, 7),
        arg(1),
        kind,
        equal(libc::SOCK_STREAM as u32, 1),
        ret(ALLOW),
        equal(libc::SOCK_SEQPACKET as u32, 1),
        ret(ALLOW),
        ret(DENIED),
    ]);
    f.push(ret(ALLOW));
    f
}

pub(crate) fn arch_supported() -> bool {
    ARCH.is_some()
}

/// Result of probing `SYS_seccomp(SECCOMP_SET_MODE_FILTER, flags, NULL)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SeccompProbe {
    /// `EFAULT`: the NULL syscall reached the kernel filter loader (real install unconfirmed).
    ReachedKernel,
    /// Unexpected nonnegative return (e.g. synthetic policy response); inconclusive.
    Inconclusive(libc::c_long),
    /// Syscall rejected by kernel or enclosing policy with an errno.
    Denied(String),
}

/// Probe whether `SYS_seccomp(SECCOMP_SET_MODE_FILTER, flags, NULL)` reaches the
/// kernel's filter loader (`EFAULT` on NULL) without installing a filter or changing
/// process state. Unexpected nonnegative returns are treated as inconclusive without
/// closing an unowned descriptor.
fn probe_set_mode_filter(flags: libc::c_ulong) -> SeccompProbe {
    // SAFETY: a NULL filter pointer is rejected with EFAULT before attaching any filter.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            flags,
            std::ptr::null::<libc::sock_fprog>(),
        )
    };
    if rc >= 0 {
        return SeccompProbe::Inconclusive(rc);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EFAULT) {
        SeccompProbe::ReachedKernel
    } else {
        SeccompProbe::Denied(err.to_string())
    }
}

pub(crate) fn probe_filter_install() -> SeccompProbe {
    probe_set_mode_filter(0)
}

pub(crate) fn probe_listener_install() -> SeccompProbe {
    probe_set_mode_filter(
        libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV,
    )
}

fn arch() -> io::Result<u32> {
    ARCH.ok_or_else(|| io::Error::other("no socket filter for this architecture"))
}

/// The filter, or an error on an architecture it is not written for. With
/// [`Sockets::Asked`], [`addresses`] must be in force too, and with [`Sockets::None`]
/// [`metadata`].
pub(super) fn sockets(allow: Sockets) -> io::Result<Vec<libc::sock_filter>> {
    let arch = arch()?;
    let mut f = vec![load(std::mem::offset_of!(libc::seccomp_data, arch))];
    for (arch, form) in std::iter::once((arch, NATIVE)).chain(COMPAT) {
        let body = calls(&form, allow);
        f.push(equal(arch, body.len() as u8));
        f.extend(body);
    }
    f.push(ret(NO_CALL));
    Ok(f)
}

/// Hand each native call that takes an address to the supervisor, and each that sets an
/// option of [`passing`]. A send without an address goes on: its socket is connected, and
/// that was checked.
pub(super) fn addresses() -> io::Result<Vec<libc::sock_filter>> {
    let ask = ret(libc::SECCOMP_RET_USER_NOTIF);
    let address = std::mem::offset_of!(libc::seccomp_data, args) + 8 * 4;
    let none = op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, 0, 1, 0);
    let mut f = vec![
        load(std::mem::offset_of!(libc::seccomp_data, nr)),
        equal(NATIVE.bind, 1),
        ask,
        equal(NATIVE.connect, 1),
        ask,
    ];
    f.extend(passing(NATIVE.setsockopt, libc::SECCOMP_RET_USER_NOTIF));
    f.extend([
        equal(NATIVE.sendto, 5),
        // Both halves of the pointer.
        load(address),
        equal(0, 2),
        load(address + 4),
        none,
        ask,
    ]);
    native(f)
}

/// Hand each native call that changes a mode or times to the supervisor.
pub(super) fn metadata() -> io::Result<Vec<libc::sock_filter>> {
    let mut f = vec![load(std::mem::offset_of!(libc::seccomp_data, nr))];
    for nr in CHANGES {
        f.extend([equal(*nr as u32, 1), ret(libc::SECCOMP_RET_USER_NOTIF)]);
    }
    native(f)
}

/// The filter for native calls alone. Any other goes on.
fn native(body: Vec<libc::sock_filter>) -> io::Result<Vec<libc::sock_filter>> {
    let mut whole = vec![
        load(std::mem::offset_of!(libc::seccomp_data, arch)),
        equal(arch()?, body.len() as u8),
    ];
    whole.extend(body);
    whole.push(ret(ALLOW));
    Ok(whole)
}

/// Install the filter on the calling thread, which must already have no_new_privs.
pub(super) fn install(filter: &[libc::sock_filter]) -> io::Result<()> {
    set(filter, 0).map(drop)
}

/// The same, and return the descriptor on which its questions come. It closes at exec.
pub(super) fn install_listener(filter: &[libc::sock_filter]) -> io::Result<OwnedFd> {
    let flags =
        libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV;
    let fd = set(filter, flags)?;
    // SAFETY: the kernel returned a new descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn set(filter: &[libc::sock_filter], flags: libc::c_ulong) -> io::Result<libc::c_long> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: the kernel copies the program, which stays live for the call.
    let done = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            flags,
            &program,
        )
    };
    if done < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(done)
}
