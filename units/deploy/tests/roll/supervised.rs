//! `status` and `check` of the Mac's helper end with their caller. Real processes: each
//! wait is for an event, a line or the end of a stream.
use hgl_ai_deploy::mac::supervise::{CANCELLED, run};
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
        let mut command = shell("cat <&2 & echo up; cat <&2");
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
