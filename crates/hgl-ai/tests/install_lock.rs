//! The lock a macOS install script runs under (`hgl-ai __install-lock DIR`, hgl-ai#1449).

#![cfg(all(unix, feature = "integration-tests"))]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// `sh -eu` under `dir`'s lock, reading `script` as an install's heredoc does.
fn start(dir: &Path, script: &str) -> Child {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hgl-ai"))
        .arg("__install-lock")
        .arg(dir)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refused lock ends the process without reading.
    let _ = child.stdin.take().unwrap().write_all(script.as_bytes());
    child
}

#[test]
fn the_script_holds_the_lock_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = start(
        dir.path(),
        "echo held\nwhile [ ! -e go ]; do sleep 0.05; done\n",
    );
    let mut line = String::new();
    BufReader::new(first.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "held\n");

    let refused = start(dir.path(), "echo ran\n").wait_with_output().unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    assert!(refused.stdout.is_empty(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("another service install is active"),
        "{refused:?}"
    );

    std::fs::write(dir.path().join("go"), "").unwrap();
    assert!(first.wait().unwrap().success());
    let after = start(dir.path(), "echo ran\n").wait_with_output().unwrap();
    assert_eq!(after.stdout, b"ran\n", "{after:?}");
}

#[test]
fn a_failed_command_or_unset_variable_ends_the_script() {
    let dir = tempfile::tempdir().unwrap();
    for script in ["false\necho on\n", "echo \"$unset_here\"\necho on\n"] {
        let output = start(dir.path(), script).wait_with_output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }
}
