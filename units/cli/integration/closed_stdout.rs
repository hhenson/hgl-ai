//! A closed stdout is a normal pipeline outcome, not a CLI panic (hgl-ai#1318).

use std::os::fd::{FromRawFd as _, OwnedFd};
use std::process::Stdio;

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
    let root = tempfile::tempdir().unwrap();

    let seat = super::install(root.path(), "seat", &["seat"]);
    super::script(&seat, r#"exec "$TEST_CLI" help --json"#);
    let output = super::cli(root.path())
        .env("TEST_CLI", super::binary())
        .args(["seat", "list"])
        .stdout(Stdio::from(closed_pipe()))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn help_exits_successfully_without_a_panic() {
    let root = tempfile::tempdir().unwrap();
    let output = super::cli(root.path())
        .arg("--help")
        .stdout(Stdio::from(closed_pipe()))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[test]
fn invalid_option_preserves_the_parse_exit_status() {
    let root = tempfile::tempdir().unwrap();
    let readable = super::cli(root.path())
        .arg("--invalid-option")
        .output()
        .unwrap();
    assert_eq!(readable.status.code(), Some(2), "{readable:?}");
    assert!(String::from_utf8_lossy(&readable.stderr).contains("--invalid-option"));

    let closed = super::cli(root.path())
        .arg("--invalid-option")
        .stderr(Stdio::from(closed_pipe()))
        .output()
        .unwrap();
    assert_eq!(closed.status.code(), Some(2), "{closed:?}");
    assert!(closed.stdout.is_empty(), "{closed:?}");
}

#[test]
fn a_closed_non_stdout_writer_returns_broken_pipe() {
    let root = tempfile::tempdir().unwrap();
    // The probe closes the read end of a pipe it creates itself: passing a write fd
    // from this process let a concurrent test thread's fork inherit the read end and
    // keep it open, so the write sometimes succeeded (hgl-ai#1772).
    let output = super::cli(root.path())
        .arg("__test-closed-writer")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
