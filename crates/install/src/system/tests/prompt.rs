//! Exercise the printed secret step on a fresh controlling terminal.

use super::*;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Stdio};

/// Reap the shell even if a terminal assertion fails before we send the input.
struct Session(Option<Child>);

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            // SAFETY: setsid made the unreaped child its own group leader.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.wait();
        }
    }
}

fn terminal() -> (File, File) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty fills both descriptors on success. Use the system defaults.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty: {}", io::Error::last_os_error());
    // SAFETY: take ownership of the two new descriptors exactly once.
    let pair = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    for fd in [&pair.0, &pair.1] {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC).unwrap();
    }
    pair
}

fn echoes(tty: &File) -> bool {
    let mut attrs = std::mem::MaybeUninit::uninit();
    // SAFETY: the slave is open and tcgetattr initializes attrs on success.
    unsafe {
        assert_eq!(libc::tcgetattr(tty.as_raw_fd(), attrs.as_mut_ptr()), 0);
        attrs.assume_init().c_lflag & libc::ECHO != 0
    }
}

pub(super) fn check(input: impl FnOnce(&mut File, libc::pid_t), continues: bool) {
    let dir = tempfile::tempdir().unwrap();
    let sys = Fake::new(dir.path(), Os::Linux);
    let mut root = Root {
        sys: &sys,
        print_only: true,
        script: Vec::new(),
    };
    root.secret("fixture", TOKEN_PROMPT, Cmd::new("write"), None)
        .unwrap();
    // Keep the session leader alive through the prompt subshell's EXIT trap.
    // Any writer or subsequent command is visible on stdout.
    let program = format!(
        "trap ':' INT TERM HUP\nsudo() {{ echo writer; }}\n{}\necho after",
        root.script.join("\n")
    );
    let (mut master, slave) = terminal();
    assert!(echoes(&slave));
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &program])
        .stdin(slave.try_clone().unwrap())
        .stdout(Stdio::piped());
    // SAFETY: only child-side session, terminal and signal setup before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            let mut mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            if libc::sigprocmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let child = command.spawn().unwrap();
    let group = child.id() as libc::pid_t;
    let mut session = Session(Some(child));
    // The actual prompt is written only after stty has disabled echo.
    let mut shown = [0; TOKEN_PROMPT.len()];
    master.read_exact(&mut shown).unwrap();
    assert_eq!(shown, TOKEN_PROMPT.as_bytes());
    assert!(!echoes(&slave));
    input(&mut master, group);
    let output = session.0.take().unwrap().wait_with_output().unwrap();
    assert!(echoes(&slave), "echo stayed off: {output:?}");
    assert_eq!(output.status.success(), continues, "{output:?}");
    assert_eq!(output.stdout, if continues { &b"after\n"[..] } else { b"" });
}
