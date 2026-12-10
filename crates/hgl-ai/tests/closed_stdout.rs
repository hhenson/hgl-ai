//! A closed stdout is a normal pipeline outcome, not a CLI panic (hgl-ai#1318).

#![cfg(all(unix, feature = "integration-tests"))]

use std::os::fd::{FromRawFd as _, OwnedFd};
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Stdio};

#[test]
fn seat_list_exits_on_sigpipe_without_a_panic() {
    let config = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        config.path(),
        "host = 'test'\n[[seat]]\nname = 'w1'\nrole = 'implementor'\nruntime = 'codex'\nmodel = 'gpt-test'\n",
    )
    .unwrap();

    let mut pipe = [0; 2];
    // SAFETY: pipe initializes two new file descriptors on success.
    assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
    // SAFETY: pipe[0] is an open read descriptor owned by this test.
    assert_eq!(unsafe { libc::close(pipe[0]) }, 0);
    // SAFETY: pipe[1] is an open write descriptor owned by this test.
    let stdout = unsafe { OwnedFd::from_raw_fd(pipe[1]) };

    let output = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .args(["seat", "list"])
        .env("HGL_AI_CONFIG", config.path())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGPIPE), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
