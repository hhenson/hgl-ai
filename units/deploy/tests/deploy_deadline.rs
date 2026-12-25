//! Mapped root runs only the scratch copy of D2. A fixed launcher replaces
//! sudo's policy and forwards the real deploy runner's stdin across UIDs.
#![cfg(all(feature = "integration", target_os = "linux"))]
use hgl_ai_deploy::sys::{self, Cmd, Expiry};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const CASE: &str = "expiry_releases_privileged_lock_and_pipes";
const ROLE: &str = "HGL_TEST_DEADLINE_ROLE";
const BINARY: &str = "usr/local/bin/hgl-ai";
/// The number of the inherited control socket. A sandboxed run has no named
/// Unix socket, only pairs (hgl-ai#3113).
const CONTROL: &str = "HGL_TEST_CONTROL_FD";

fn control() -> UnixStream {
    let fd = std::env::var(CONTROL).unwrap().parse().unwrap();
    // SAFETY: `expires` left this descriptor open across exec for this
    // process, which takes it once.
    unsafe { OwnedFd::from_raw_fd(fd) }.into()
}

fn launcher() {
    // The credentials of a pair name the process that made it. Making it here
    // lets mapped root read this launcher's user and process group from it.
    let (mut conn, peer) = UnixStream::pair().unwrap();
    let input = io::stdin();
    let fds = [input.as_fd(), peer.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut msg = SendAncillaryBuffer::new(&mut space);
    assert!(msg.push(SendAncillaryMessage::ScmRights(&fds)));
    let iov = [IoSlice::new(b"s")];
    let mut control = control();
    sendmsg(&control, &iov, &mut msg, SendFlags::empty()).unwrap();
    drop(peer);
    // Drop the launcher's copy before signalling readiness. Control socket
    // EOF alone doesn't order the close of other descriptors on exit.
    rustix::stdio::dup2_stdin(File::open("/dev/null").unwrap()).unwrap();
    let mut ready = [0];
    conn.read_exact(&mut ready).unwrap();
    fs::write("result/ready", ready).unwrap();
    // Only now can the time of the caller run out.
    control.write_all(&ready).unwrap();
    // Retain both output pipes while the privileged helper is running.
    let _ = conn.read(&mut ready).unwrap();
}

fn deploy() {
    // SAFETY: getuid takes no arguments.
    assert_eq!(unsafe { libc::getuid() }, 1);
    let mut control = control();
    let cmd = Cmd::new("./fixture")
        .args(["--exact", CASE, "--nocapture"])
        .env(ROLE, "launcher");
    let expiry = Arc::new(OnceLock::new());
    let expire = {
        let (expiry, mut control) = (expiry.clone(), control.try_clone().unwrap());
        std::thread::spawn(move || {
            let mut word = [0];
            control.read_exact(&mut word).unwrap();
            assert_eq!(word, *b"e");
            expiry.set(Instant::now()).unwrap();
        })
    };
    let expiry = Expiry::Set(expiry);
    let out = if std::env::var("HGL_TEST_VERB").unwrap() == "install" {
        let reserve = || {
            let binary = File::open(BINARY).unwrap();
            binary.try_lock().unwrap();
            binary
        };
        // Reopen stdin on a fresh file description. The child can take a
        // shared lock before exiting only if the worker dropped its copy.
        let relock =
            Cmd::new("/bin/sh").args(["-c", r#"exec /usr/bin/flock -s 0 <"$1""#, "sh", BINARY]);
        // Only a guard against a hang, as long as that of the whole fixture.
        let guard = Expiry::At(Instant::now() + Duration::from_secs(60));
        let result = sys::run_reserved_fixture(relock, reserve(), guard).unwrap();
        assert!(result.ok(), "worker retained the reservation: {result:?}");
        sys::run_reserved_fixture(cmd, reserve(), expiry)
    } else {
        sys::run_deadline_fixture(cmd, expiry)
    }
    .unwrap();
    expire.join().unwrap();
    assert_eq!(fs::read("result/ready").unwrap(), b"r");
    assert!(out.timed_out && !out.ok());
    eprintln!("UID 1 timed out after the UID 0 helper acquired the lock and retained both pipes");
    // Keep the process alive while its native worker reaps the launcher.
    control.write_all(b"c").unwrap();
    assert_eq!(control.read(&mut [0]).unwrap(), 0);
}

/// The launcher's stdin and the other end of the pair that the launcher made.
fn receive_launcher(control: &UnixStream) -> (OwnedFd, UnixStream) {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut msg = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0];
    recvmsg(
        control,
        &mut [IoSliceMut::new(&mut byte)],
        &mut msg,
        RecvFlags::CMSG_CLOEXEC,
    )
    .unwrap();
    assert_eq!(byte, *b"s");
    let Some(RecvAncillaryMessage::ScmRights(mut fds)) = msg.drain().next() else {
        panic!("missing launcher descriptors");
    };
    (fds.next().unwrap(), fds.next().unwrap().into())
}

const HELPER: &str = "./usr/local/sbin/hgl-ai-deploy";

fn check_dispatch() {
    // A sentinel immediately before lock_state distinguishes refusal from
    // attempting a nonblocking lock, even if the helper exits quickly.
    fs::write("quick", "").unwrap();
    for verb in ["status", "check"] {
        let (gone, socket) = UnixStream::pair().unwrap();
        drop(gone);
        for input in [Stdio::piped(), Stdio::null(), OwnedFd::from(socket).into()] {
            let reply = Command::new(HELPER)
                .args(["--supervised", verb])
                .stdin(input)
                .output()
                .unwrap();
            assert!(!reply.status.success(), "{reply:?}");
            assert!(reply.stdout.is_empty());
            assert!(!std::path::Path::new("attempted").exists(), "{reply:?}");
        }
        eprintln!("{verb}: pipe, null and disconnected socket refused before lock");
    }
    for input in [
        Stdio::null(),
        Stdio::piped(),
        File::open(HELPER).unwrap().into(),
    ] {
        let reply = Command::new(HELPER)
            .args(["--reserved", "install"])
            .stdin(input)
            .output()
            .unwrap();
        assert_eq!(reply.stderr, b"deploy: executable reservation required\n");
        assert!(!std::path::Path::new("attempted").exists());
    }
    for verb in ["install", "rollback"] {
        let reply = Command::new(HELPER)
            .args(["--supervised", verb])
            .output()
            .unwrap();
        assert_eq!(reply.status.code(), Some(2));
        assert!(!std::path::Path::new("attempted").exists());
    }
    for verb in ["status", "check", "rollback"] {
        let reply = Command::new(HELPER)
            .arg(verb)
            .stdin(Stdio::piped())
            .output()
            .unwrap();
        assert_eq!(reply.status.code(), Some(i32::from(verb != "status")));
        assert_eq!(reply.stdout, b"quick\n");
        assert!(reply.stderr.is_empty());
        fs::remove_file("attempted").unwrap();
    }
    eprintln!("all four ordinary verbs reached the original dispatch");
}

fn mapped_root() {
    // SAFETY: getuid takes no arguments.
    assert_eq!(unsafe { libc::getuid() }, 0);
    // The caller keeps its peer open until the supervisor reports the
    // actual helper result. Neither success nor refusal needs cancellation.
    check_dispatch();
    for (verb, code) in [("status", 0), ("check", 1)] {
        let (_caller, input) = UnixStream::pair().unwrap();
        let reply = Command::new(HELPER)
            .args(["--supervised", verb])
            .stdin(OwnedFd::from(input))
            .output()
            .unwrap();
        assert_eq!(reply.status.code(), Some(code), "{reply:?}");
        assert_eq!(reply.stderr, b"deploy: supervised\n");
        assert_eq!(reply.stdout, b"quick\n");
    }
    fs::remove_file("quick").unwrap();
    for verb in ["status", "check", "install"] {
        expires(verb);
    }
}

fn expires(verb: &str) {
    let (mut control, theirs) = UnixStream::pair().unwrap();
    // The duplicate stays open across exec, in the caller and its launcher.
    let theirs = rustix::io::dup(theirs).unwrap();
    let mut caller = Command::new("setpriv")
        .args([
            "--reuid=1",
            "--regid=1",
            "--clear-groups",
            "./fixture",
            "--exact",
            CASE,
            "--nocapture",
        ])
        .env(ROLE, "deploy")
        .env("HGL_TEST_VERB", verb)
        .env(CONTROL, theirs.as_raw_fd().to_string())
        .spawn()
        .unwrap();
    // Only the caller's side holds the other end now: its exit is an EOF here.
    drop(theirs);
    let (input, mut conn) = receive_launcher(&control);
    let peer = rustix::net::sockopt::socket_peercred(&conn).unwrap();
    assert_eq!(peer.uid.as_raw(), 1);
    let reserved = verb == "install";
    let mode = if reserved {
        "--reserved"
    } else {
        "--supervised"
    };
    let mut helper = Command::new(HELPER)
        .process_group(peer.pid.as_raw_pid())
        .args([mode, verb])
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(helper.stdout.take().unwrap());
    let mut err = BufReader::new(helper.stderr.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line, "locked\n");
    if !reserved {
        err.read_line(&mut line).unwrap();
        assert_eq!(line, "locked\ndeploy: supervised\n");
    }
    err.read_line(&mut line).unwrap();
    assert!(line.ends_with("retained\n"));
    let lock = File::open("var/lib/hgl-ai-deploy/private").unwrap();
    assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
    assert!(!std::path::Path::new("result/ready").exists());
    conn.write_all(b"r").unwrap();
    // The locks are held and the launcher has said so: now the caller expires.
    let mut ready = [0];
    control.read_exact(&mut ready).unwrap();
    assert_eq!(ready, *b"r");
    control.write_all(b"e").unwrap();
    let mut expired = [0];
    control.read_exact(&mut expired).unwrap();
    assert_eq!(expired, *b"c");
    assert_eq!(conn.read(&mut [0]).unwrap(), 0);
    // Exit of the unprivileged launcher alone is insufficient.
    if reserved {
        // The unprivileged caller expired, its launcher is gone and the
        // privileged install has not yet committed. Only D2 still owns it.
        let current = File::open(BINARY).unwrap();
        assert!(matches!(
            current.try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
        assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        fs::write("hold", "release\n").unwrap();
        assert_eq!(helper.wait().unwrap().code(), Some(9));
        current.try_lock_shared().unwrap();
        eprintln!("install: reservation survived launcher expiry until privileged exit");
    } else {
        assert_eq!(helper.wait().unwrap().code(), Some(124));
    }
    assert_eq!(out.read_to_string(&mut line).unwrap(), 0);
    assert_eq!(err.read_to_string(&mut line).unwrap(), 0);
    lock.try_lock().unwrap();
    drop(control);
    assert!(caller.wait().unwrap().success());
    fs::remove_file("result/ready").unwrap();
    eprintln!("{verb}: both privileged pipes reached EOF and the deployment lock was reacquired");
}

#[test]
fn expiry_releases_privileged_lock_and_pipes() {
    match std::env::var(ROLE).as_deref() {
        Ok("launcher") => return launcher(),
        Ok("deploy") => return deploy(),
        Ok("root") => return mapped_root(),
        _ => {}
    }
    let root = tempfile::tempdir().unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        root.path().join("fixture"),
    )
    .unwrap();
    let src = std::env::current_dir().unwrap().join("helper");
    let status = Command::new("podman").current_dir(root.path())
        .args(["unshare", "sh", "-ec", r#"
            chmod 0711 .
            chmod 0755 fixture
            mkdir -p usr/local/bin usr/local/sbin usr/local/libexec var/lib/hgl-ai-deploy/private result
            touch usr/local/bin/hgl-ai
            chmod 0755 usr/local/bin/hgl-ai
            chmod 0700 var/lib/hgl-ai-deploy/private
            chown 1 result
            trap 'chown -R 0 result' EXIT
            sed 's|^root=/$|root=.|; s|^profile=.*|profile=./profile|; s|^state=.*|state=./var/lib/hgl-ai-deploy/private|' "$1/common.sh" > usr/local/sbin/common.sh
            sed 's|^case \$0 in .*|base=./usr/local/sbin|
                /^lock_state$/d
                /^read_profile$/d
                /^current$/d
                /^case \$live in/,/^esac$/d
                /^if .*--reserved.*then/i\
                binary=usr/local/bin/hgl-ai
                /^# Pin each/i\
                : > attempted; lock_state; \
                [ "$(/usr/bin/id -u)" = 0 ] || exit 1; \
                if [ -f quick ]; then echo quick; [ "$1" = status ]; exit; fi; \
                echo locked; echo retained >&2; read release < hold; exit 9
                ' "$1/hgl-ai-deploy" > usr/local/sbin/hgl-ai-deploy
            chmod 0755 usr/local/sbin/hgl-ai-deploy
            mkfifo hold
            /usr/bin/timeout --signal=KILL 60 /usr/bin/unshare --pid --fork --kill-child ./fixture --exact "$2" --nocapture
        "#, "sh"]).arg(src).arg(CASE).env(ROLE, "root").status().unwrap();
    assert!(
        status.success(),
        "privileged cancellation fixture failed or hung: {status}"
    );
}
