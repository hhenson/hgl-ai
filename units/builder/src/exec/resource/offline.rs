//! Add a network restriction to cap's Linux build profile. Cargo needs
//! connected Unix pairs for process creation. Cap itself needs local IPC
//! for admission and denies named Unix sockets to the step.
use std::{io, os::unix::process::CommandExt, process::Command};

pub(in crate::exec) fn restrict(command: &mut Command) {
    // SAFETY: only stack data and async-signal-safe system calls after fork.
    unsafe {
        command.pre_exec(install);
    }
}

fn install() -> io::Result<()> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => 0xc000003e,
        "aarch64" => 0xc00000b7,
        _ => return Err(io::ErrorKind::Unsupported.into()),
    };
    let op = |code: u32, k, jt, jf| libc::sock_filter {
        code: code as u16,
        k,
        jt,
        jf,
    };
    let load = |offset| op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0, 0);
    let eq = |value, yes, no| op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, value, yes, no);
    let ret = |value| op(libc::BPF_RET | libc::BPF_K, value, 0, 0);
    let deny = ret(libc::SECCOMP_RET_ERRNO | libc::EACCES as u32);
    let mut filter = [
        load(std::mem::offset_of!(libc::seccomp_data, arch) as u32),
        eq(arch, 1, 0),
        deny,
        load(std::mem::offset_of!(libc::seccomp_data, nr) as u32),
        // Reject the alternate x32 ABI too.
        op(
            libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K,
            0x40000000,
            4,
            0,
        ),
        eq(libc::SYS_socket as u32, 1, 0),
        eq(libc::SYS_socketpair as u32, 0, 3),
        load(std::mem::offset_of!(libc::seccomp_data, args) as u32),
        eq(libc::AF_UNIX as u32, 1, 0),
        deny,
        ret(libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: the filter and program live until the kernel has copied them.
    // A failed install aborts the launch before any producer can run.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}
