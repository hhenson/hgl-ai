//! `status` and `check` of the Mac's helper end with their caller. Real processes: each
//! wait is for an event, a line or the end of a stream.
use hgl_ai_deploy::mac::supervise::{CANCELLED, run};
use hgl_ai_deploy::sys::{Cmd, run_alone_fixture};
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

fn shell(script: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script]);
    command
}

#[test]
fn a_verb_ends_with_its_own_status() {
    let (peer, _caller) = UnixStream::pair().unwrap();
    assert_eq!(run(peer, &mut shell("exit 7")).unwrap(), 7);
}

#[test]
fn nothing_starts_for_a_caller_that_has_gone() {
    let (peer, caller) = UnixStream::pair().unwrap();
    drop(caller);
    assert!(run(peer, &mut shell("exit 0")).is_err());
}

/// The verb and what it started hold the other end of `out` until they have ended.
#[test]
fn a_verb_and_its_children_end_with_the_caller() {
    let (peer, caller) = UnixStream::pair().unwrap();
    let (out, held) = std::io::pipe().unwrap();
    // Nobody writes to this one, so its readers stay.
    let (never, _writer) = std::io::pipe().unwrap();
    let ran = std::thread::spawn(move || {
        // The child signals readiness itself. After that the shell only waits,
        // so cancellation cannot race the creation of another process.
        let mut command = shell("(printf 'up\\n'; read -r line <&2) & wait");
        command.stdout(Stdio::from(held)).stderr(Stdio::from(never));
        run(peer, &mut command).unwrap()
    });
    let mut out = BufReader::new(out);
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line, "up\n");
    drop(caller);
    assert_eq!(ran.join().unwrap(), CANCELLED);
    assert_eq!(out.read_to_end(&mut Vec::new()).unwrap(), 0);
}

const FIFO: &str = "DEPLOY_TEST_FIFO";

/// The verb of the test below, in a process of its own: a tool under the runner that the
/// helper gives launchctl and the others.
#[test]
#[ignore = "started by the test below"]
fn a_verb_that_runs_a_tool() {
    let Some(fifo) = std::env::var_os(FIFO) else {
        return;
    };
    // The tool holds one FIFO open and waits for a writer of the other, who never comes.
    let script = "exec 3>\"$1\"; echo up >&3; read -r line <\"$1.never\"";
    let fifo = fifo.into_string().unwrap();
    let tool = Cmd::new("/bin/sh").args(["-c", script, "tool", &fifo]);
    let hour = std::time::Duration::from_secs(3600);
    run_alone_fixture(tool, std::time::Instant::now() + hour).unwrap();
}

#[test]
fn a_tool_that_a_verb_waits_for_ends_with_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir
        .path()
        .join("fifo")
        .into_os_string()
        .into_string()
        .unwrap();
    for path in [fifo.clone(), format!("{fifo}.never")] {
        let path = std::ffi::CString::new(path).unwrap();
        // SAFETY: the path is a C string.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }
    let (peer, caller) = UnixStream::pair().unwrap();
    let mut verb = Command::new(std::env::current_exe().unwrap());
    verb.args([
        "--ignored",
        "--exact",
        "supervised::a_verb_that_runs_a_tool",
    ])
    .env(FIFO, &fifo)
    .stdout(Stdio::null());
    let ran = std::thread::spawn(move || run(peer, &mut verb).unwrap());
    // Opens once the tool has it open.
    let mut out = BufReader::new(std::fs::File::open(&fifo).unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line, "up\n");
    drop(caller);
    assert_eq!(ran.join().unwrap(), CANCELLED);
    // The end of the stream: the tool has gone.
    assert_eq!(out.read_to_end(&mut Vec::new()).unwrap(), 0);
}
