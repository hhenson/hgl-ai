//! Refuse named Unix sockets (hgl-ai#3001). Landlock below ABI 9 does not restrict
//! connecting to one, so a run could ask the user's systemd, or any other daemon of the
//! login, to start a process outside the sandbox and the cap. A filter cannot see a
//! socket's path, so every one is refused until hgl-ai#3096.
//!
//! Each refusal is an error to the caller, never a signal. Connected stream pairs stay.
//! A datagram pair does not: either end can still send to any named datagram socket.
use std::io;

const AF_UNIX: u32 = libc::AF_UNIX as u32;
const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
const DENIED: u32 = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
// What a kernel that has io_uring turned off answers. Its users then go on without it.
const NO_RING: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
const NO_CALL: u32 = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;

// The system calls that make a socket, by the number each call form gives them.
struct Calls {
    socket: u32,
    socketpair: u32,
    io_uring_setup: u32,
    // The 32-bit call that takes its arguments from memory, where a filter cannot look.
    socketcall: Option<u32>,
}

const NATIVE: Calls = Calls {
    socket: libc::SYS_socket as u32,
    socketpair: libc::SYS_socketpair as u32,
    io_uring_setup: libc::SYS_io_uring_setup as u32,
    socketcall: None,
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
        socketcall: Some(102),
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

fn calls(form: &Calls) -> Vec<libc::sock_filter> {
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

/// The filter, or an error on an architecture it is not written for.
pub(super) fn sockets() -> io::Result<Vec<libc::sock_filter>> {
    let arch = ARCH.ok_or_else(|| io::Error::other("no socket filter for this architecture"))?;
    let mut f = vec![load(std::mem::offset_of!(libc::seccomp_data, arch))];
    for (arch, form) in std::iter::once((arch, NATIVE)).chain(COMPAT) {
        let body = calls(&form);
        f.push(equal(arch, body.len() as u8));
        f.extend(body);
    }
    f.push(ret(NO_CALL));
    Ok(f)
}

/// Install the filter on the calling thread, which must already have no_new_privs.
pub(super) fn install(filter: &[libc::sock_filter]) -> io::Result<()> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: the kernel copies the program, which stays live for the call.
    if unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &program,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
