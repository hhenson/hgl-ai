//! A closed stdout is a normal pipeline outcome, not a CLI panic (hgl-ai#1318).

#![cfg(all(unix, feature = "integration-tests"))]

use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::process::{Command, Stdio};

fn closed_pipe() -> OwnedFd {
    let mut pipe = [0; 2];
    // SAFETY: pipe initializes two new file descriptors on success.
    assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
    // SAFETY: pipe[0] is an open read descriptor owned by this test.
    assert_eq!(unsafe { libc::close(pipe[0]) }, 0);
    // SAFETY: pipe[1] is an open write descriptor owned by this test.
    unsafe { OwnedFd::from_raw_fd(pipe[1]) }
}

#[test]
fn seat_list_exits_successfully_without_a_panic() {
    let config = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        config.path(),
        "host = 'test'\n[[seat]]\nname = 'w1'\nrole = 'implementor'\nruntime = 'codex'\nmodel = 'gpt-test'\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .args(["seat", "list"])
        .env("HGL_AI_CONFIG", config.path())
        .stdout(Stdio::from(closed_pipe()))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn help_exits_successfully_without_a_panic() {
    let output = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .arg("--help")
        .stdout(Stdio::from(closed_pipe()))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn a_closed_non_stdout_writer_returns_broken_pipe() {
    let writer = closed_pipe();
    let output = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .arg("__test-closed-writer")
        .arg(writer.as_raw_fd().to_string())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
