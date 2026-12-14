//! Exercise the printed secret step on a fresh pseudo-terminal.

use super::*;
use hgl_ai_test_hub::exit::Exit;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::retry_on_intr;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsFd, AsRawFd as _, FromRawFd as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, Stdio};

/// Reap the shell even if a terminal assertion fails before we send the input.
struct Session(Option<Child>);

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            // SAFETY: the unreaped child leads its own process group.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.wait();
        }
    }
}

fn terminal() -> (File, File) {
    // Some openpty implementations use shared storage for the slave name.
    static OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = OPEN.lock().unwrap();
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
    // Start from the line discipline the test drives, regardless of host defaults.
    let mut attrs = settings(&pair.1);
    attrs.c_lflag |= libc::ECHO | libc::ICANON;
    attrs.c_cc[libc::VEOF] = 4;
    // SAFETY: apply the initialized settings to the same open slave.
    assert_eq!(
        unsafe { libc::tcsetattr(pair.1.as_raw_fd(), libc::TCSANOW, &attrs) },
        0
    );
    pair
}

fn settings(tty: &File) -> libc::termios {
    let mut attrs = std::mem::MaybeUninit::uninit();
    // SAFETY: the slave is open and tcgetattr initializes attrs on success.
    unsafe {
        assert_eq!(libc::tcgetattr(tty.as_raw_fd(), attrs.as_mut_ptr()), 0);
        attrs.assume_init()
    }
}

fn echoes(tty: &File) -> bool {
    settings(tty).c_lflag & libc::ECHO != 0
}

pub(super) fn check(name: &str, input: impl Fn(&mut File, libc::pid_t), continues: bool) {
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
    // Keep the slave independent of the shell's session lifetime on Darwin.
    // stty and read use the inherited slave. The prompt pipe closes on early exit
    // even though the parent keeps its slave open to check the final echo state.
    let inherited = program
        .replace("</dev/tty", "<&0")
        .replace(">/dev/tty", ">&2");
    let mut shell = Command::new("/bin/sh");
    shell
        .args(["-c", &inherited])
        .process_group(0)
        .stderr(Stdio::piped());
    run(shell, name, &input, continues);

    // Also exercise the unmodified /dev/tty redirections on the Ubuntu path.
    #[cfg(target_os = "linux")]
    {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", &program]);
        // SAFETY: make the slave the child's controlling terminal before exec.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        run(shell, name, &input, continues);
    }
}

fn run(mut command: Command, name: &str, input: &impl Fn(&mut File, libc::pid_t), continues: bool) {
    let (mut master, slave) = terminal();
    assert!(echoes(&slave));
    command
        .stdin(slave.try_clone().unwrap())
        .stdout(Stdio::piped());
    // SAFETY: only child-side signal setup before exec.
    unsafe {
        command.pre_exec(|| {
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
    drop(command);
    let group = child.id() as libc::pid_t;
    let mut session = Session(Some(child));
    let child = session.0.as_mut().unwrap();
    let exit = Exit::listen(child.id()).expect("register shell exit before sending input");
    let pipe = child.stderr.take();
    let mode = if pipe.is_some() {
        "inherited tty"
    } else {
        "/dev/tty"
    };
    // One hang guard across partial prompt reads, interrupted syscalls and shell exit.
    let deadline = Instant::now() + Duration::from_secs(5);
    let wait = |events: &mut [PollFd<'_>], phase: &str| {
        let ready = retry_on_intr(|| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            poll(events, Some(&remaining.try_into().unwrap()))
        })
        .unwrap();
        assert!(ready > 0, "{mode}, {name}: hung waiting for {phase}");
    };

    // The parent keeps the slave open, so an early exit need not give the master EOF.
    let source = pipe.as_ref().map_or_else(|| master.as_fd(), AsFd::as_fd);
    let mut shown = [0; TOKEN_PROMPT.len()];
    let mut used = 0;
    while used < shown.len() {
        let mut events = [
            PollFd::new(&source, PollFlags::IN),
            PollFd::new(&exit, PollFlags::IN),
        ];
        wait(&mut events, "the complete token prompt");
        assert!(
            events[1].revents().is_empty(),
            "{mode}, {name}: shell exited before input"
        );
        assert!(
            events[0].revents().contains(PollFlags::IN),
            "{mode}, {name}: prompt stream closed"
        );
        let n = retry_on_intr(|| rustix::io::read(source, &mut shown[used..])).unwrap();
        assert_ne!(n, 0, "{mode}, {name}: EOF in prompt");
        used += n;
    }
    assert_eq!(shown, TOKEN_PROMPT.as_bytes(), "{mode}, {name}");
    assert!(!echoes(&slave));
    input(&mut master, group);
    let mut exited = [PollFd::new(&exit, PollFlags::IN)];
    wait(&mut exited, "shell exit after input");
    assert!(
        exited[0].revents().contains(PollFlags::IN),
        "{mode}, {name}: {exited:?}"
    );
    // A descendant retaining stdout must not turn cleanup into another blocking wait.
    let mut stdout = child.stdout.take().unwrap();
    rustix::fs::fcntl_setfl(&stdout, rustix::fs::OFlags::NONBLOCK).unwrap();
    let mut output = Vec::new();
    stdout
        .read_to_end(&mut output)
        .expect("shell exited with stdout still open");
    let status = session.0.take().unwrap().wait().unwrap();
    assert!(echoes(&slave), "{mode}, {name}: echo stayed off: {status}");
    assert_eq!(status.success(), continues, "{mode}, {name}: {status}");
    assert_eq!(output, if continues { &b"after\n"[..] } else { b"" });
}
